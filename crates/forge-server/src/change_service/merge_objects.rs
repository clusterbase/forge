use std::{
    collections::{HashSet, VecDeque},
    sync::Arc,
};

use forge_core::{GitObjectId, MAX_SEGMENT_BYTES, MAX_SEGMENT_OBJECTS, SEGMENT_FORMAT_VERSION};
use forge_objects::{GitObject, MergeError, encode_segment, merge_commits, validate_segment};
use forge_postgres::{
    ChangeMergePublication, ChangeRecord, PublicationAttemptStart, PublishSegment,
    protect_publication_upload, start_publication_attempt,
};
use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use sha2::{Digest as _, Sha256};
use tokio::sync::Semaphore;
use tokio_postgres::Client;
use tonic::Status;
use uuid::Uuid;

use crate::{ObjectReader, storage::ImmutableStore};

// The permit remains with the blocking merge even when the RPC times out.
static MERGE_SLOTS: std::sync::LazyLock<Arc<Semaphore>> =
    std::sync::LazyLock::new(|| Arc::new(Semaphore::new(2)));

pub(crate) async fn prepare<S: ImmutableStore + Send + Sync + 'static>(
    database: &Client,
    authority: &S,
    reader: &ObjectReader,
    change: &ChangeRecord,
) -> Result<Option<ChangeMergePublication>, Status> {
    prepare_with_slots(database, authority, reader, change, &MERGE_SLOTS).await
}

pub(crate) async fn prepare_with_slots<S: ImmutableStore + Send + Sync + 'static>(
    database: &Client,
    authority: &S,
    reader: &ObjectReader,
    change: &ChangeRecord,
    slots: &Arc<Semaphore>,
) -> Result<Option<ChangeMergePublication>, Status> {
    let target = change.revision().base_commit_id();
    let head = change.revision().head_commit_id();
    match super::landing_preflight::prove_fast_forward(
        database,
        authority,
        reader,
        change.repository_id(),
        target,
        head,
    )
    .await
    {
        Ok(()) => return Ok(None),
        Err(error) if error.code() == tonic::Code::FailedPrecondition => {}
        Err(error) => return Err(error),
    }
    let permit = Arc::clone(slots)
        .try_acquire_owned()
        .map_err(|_| Status::resource_exhausted("merge capacity exhausted"))?;
    let objects = load_graph(
        database,
        authority,
        reader,
        change.repository_id(),
        [target, head],
    )
    .await?;
    let directory = reader
        .temporary_directory()
        .map_err(|_| Status::internal("merge workspace unavailable"))?;
    let (objects, _permit) = tokio::task::spawn_blocking(move || {
        (
            merge_commits(directory.path(), &objects, target, head),
            permit,
        )
    })
    .await
    .map_err(|_| Status::internal("merge task failed"))?;
    let objects = objects.map_err(|error| match error {
        MergeError::Conflict => Status::failed_precondition(error.to_string()),
        MergeError::Limit => Status::resource_exhausted(error.to_string()),
        _ => Status::internal("merge construction failed"),
    })?;
    upload(database, authority, change.repository_id(), objects)
        .await
        .map(Some)
}

async fn upload<S: ImmutableStore>(
    database: &Client,
    authority: &S,
    repository_id: Uuid,
    objects: Vec<GitObject>,
) -> Result<ChangeMergePublication, Status> {
    let commit_id = *objects
        .last()
        .ok_or_else(|| Status::internal("missing merge commit"))?
        .id();
    let bytes = encode_segment(&objects)
        .map_err(|_| Status::resource_exhausted("merge segment exceeds limits"))?
        .into_bytes();
    let attempt_id = Uuid::new_v4();
    let checksum = Sha256::digest(&bytes).into();
    let attempt = start_publication_attempt(database, repository_id, attempt_id, checksum)
        .await
        .map_err(|_| Status::internal("merge upload lease failed"))?;
    let PublicationAttemptStart::Started(attempt) = attempt else {
        return Err(Status::internal("unexpected merge upload replay"));
    };
    let id = Uuid::new_v4();
    let object_key = format!("{}segments/{id}", attempt.upload_key_prefix());
    protect_publication_upload(database, repository_id, attempt_id, &object_key)
        .await
        .map_err(|_| Status::internal("merge upload protection failed"))?;
    let checksum = authority
        .create(&object_key, bytes.clone())
        .await
        .map_err(|_| Status::unavailable("merge object upload failed"))?;
    let read_back = authority
        .read(&object_key, bytes.len())
        .await
        .map_err(|_| Status::unavailable("merge object verification failed"))?;
    if bytes != read_back {
        return Err(Status::data_loss("merge object verification mismatch"));
    }
    let index =
        validate_segment(&read_back).map_err(|_| Status::data_loss("invalid merge segment"))?;
    let publications = crate::publication_workflow::catalog_objects(&objects, &index)
        .map_err(|_| Status::internal("merge object catalog failed"))?;
    Ok(ChangeMergePublication {
        attempt_id,
        commit_id,
        segment: PublishSegment {
            id,
            object_key,
            format_version: SEGMENT_FORMAT_VERSION,
            byte_length: bytes.len() as u64,
            checksum,
            objects: publications,
        },
    })
}

pub(crate) async fn load_graph<S: ImmutableStore + Send + Sync + 'static>(
    database: &Client,
    authority: &S,
    reader: &ObjectReader,
    repository_id: Uuid,
    roots: [GitObjectId; 2],
) -> Result<Vec<GitObject>, Status> {
    // Count unique objects when enqueued, so shared ancestors cannot inflate
    // either the frontier or the total budget. Chains still need one query per level.
    const METADATA_BATCH: usize = 256;
    const BODY_CONCURRENCY: usize = 8;
    let mut visited = HashSet::from(roots);
    let mut pending = visited.iter().copied().collect::<VecDeque<_>>();
    let mut objects = Vec::new();
    let mut bytes = 0u64;
    while !pending.is_empty() {
        let batch: Vec<_> = pending.drain(..pending.len().min(METADATA_BATCH)).collect();
        let locations = forge_postgres::find_published_objects(database, repository_id, &batch)
            .await
            .map_err(|error| {
                crate::source_service::map_object_read_error(
                    &crate::ObjectReadError::Catalog(error),
                    "merge source",
                )
            })?;
        if locations.len() != batch.len() {
            return Err(crate::source_service::map_object_read_error(
                &crate::ObjectReadError::NotFound,
                "merge source",
            ));
        }
        // Reserve all bytes before starting any body reads. The accounting
        // includes completed objects and every queued/in-flight body, not just
        // futures that have finished. ObjectReader validates exact lengths.
        for (_, location) in &locations {
            bytes = bytes.saturating_add(location.byte_length());
            if bytes > MAX_SEGMENT_BYTES {
                return Err(Status::resource_exhausted("merge graph exceeds byte limit"));
            }
        }
        let mut reads = stream::iter(locations)
            .map(|(id, location)| async move {
                let (kind, data) = reader
                    .read_located_parts_from(authority, repository_id, id, &location)
                    .await
                    .map_err(|error| {
                        crate::source_service::map_object_read_error(&error, "merge source")
                    })?;
                GitObject::new(kind, data.to_vec())
                    .map_err(|_| Status::data_loss("invalid merge source"))
            })
            .buffer_unordered(BODY_CONCURRENCY);
        // These futures are owned here: errors or RPC cancellation drop all
        // outstanding reads; no detached fetch workers survive this traversal.
        while let Some(object) = reads.try_next().await? {
            for reference in object.references() {
                if !visited.insert(reference.id()) {
                    continue;
                }
                if visited.len() > MAX_SEGMENT_OBJECTS {
                    return Err(Status::resource_exhausted(
                        "merge graph exceeds object limit",
                    ));
                }
                pending.push_back(reference.id());
            }
            objects.push(object);
        }
    }
    Ok(objects)
}
