use std::collections::HashSet;

use forge_core::{
    GitObjectKind, MAX_GIT_OBJECT_BYTES, MAX_IMPORT_BYTES, MAX_IMPORT_OBJECTS, MAX_IMPORT_SEGMENTS,
    MAX_SEGMENT_BYTES, MAX_SEGMENT_OBJECTS, SEGMENT_FORMAT_VERSION,
};
use tokio_postgres::{Client, Transaction};
use uuid::Uuid;

use crate::ObjectPublication;

use super::{
    ImportSegment, ImportSegmentReceipt, RepositoryImportError, StageImportSegment,
    import_segment_object_key, load_segment_receipt, lock_active_import,
    repository_has_published_state, validate_maximum,
};

/// Stages one verified durable segment and returns its idempotent receipt.
///
/// # Errors
///
/// Returns a typed rejection for invalid, conflicting, unauthorized, expired,
/// unprotected, duplicate, or non-empty import state, or the database error
/// that aborts staging.
pub async fn stage_import_segment(
    client: &mut Client,
    command: &StageImportSegment<'_>,
) -> Result<ImportSegmentReceipt, RepositoryImportError> {
    execute_stage_import_segment(
        client,
        command.actor_id,
        command.repository_id,
        command.attempt_id,
        command.position,
        command.segment,
    )
    .await
}

async fn execute_stage_import_segment(
    client: &mut Client,
    actor_id: Uuid,
    repository_id: Uuid,
    attempt_id: Uuid,
    position: u16,
    segment: &ImportSegment,
) -> Result<ImportSegmentReceipt, RepositoryImportError> {
    validate_segment(repository_id, attempt_id, position, segment)?;
    let transaction = client.transaction().await?;
    lock_active_import(&transaction, actor_id, repository_id, attempt_id).await?;
    if repository_has_published_state(&transaction, repository_id).await? {
        transaction.rollback().await?;
        return Err(RepositoryImportError::RepositoryNotEmpty);
    }
    if let Some(receipt) =
        load_segment_receipt(&transaction, repository_id, attempt_id, position).await?
    {
        if receipt.checksum == segment.checksum {
            transaction.commit().await?;
            return Ok(receipt);
        }
        transaction.rollback().await?;
        return Err(RepositoryImportError::ItemConflict);
    }
    let protected: bool = transaction
        .query_one(
            "SELECT EXISTS ( \
                 SELECT 1 FROM publication_uploads \
                 WHERE repository_id = $1 AND publication_attempt_id = $2 \
                   AND object_key = $3 \
             )",
            &[&repository_id, &attempt_id, &segment.object_key],
        )
        .await?
        .try_get(0)?;
    if !protected {
        transaction.rollback().await?;
        return Err(RepositoryImportError::UploadNotProtected);
    }
    enforce_aggregate_segment_limits(&transaction, repository_id, attempt_id, segment).await?;
    let object_ids = segment
        .objects
        .iter()
        .map(|object| object.id.as_bytes().as_slice())
        .collect::<Vec<_>>();
    let duplicate: bool = transaction
        .query_one(
            "SELECT EXISTS ( \
                 SELECT 1 FROM import_objects \
                 WHERE repository_id = $1 AND import_attempt_id = $2 \
                   AND object_id = ANY($3::BYTEA[]) \
             )",
            &[&repository_id, &attempt_id, &object_ids],
        )
        .await?
        .try_get(0)?;
    if duplicate {
        transaction.rollback().await?;
        return Err(RepositoryImportError::DuplicateObject);
    }
    let receipt =
        insert_staged_segment(&transaction, repository_id, attempt_id, position, segment).await?;
    transaction.commit().await?;
    Ok(receipt)
}

async fn insert_staged_segment(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    attempt_id: Uuid,
    position: u16,
    segment: &ImportSegment,
) -> Result<ImportSegmentReceipt, RepositoryImportError> {
    let segment_id = Uuid::new_v4();
    let database_position =
        i16::try_from(position).map_err(|_| RepositoryImportError::InvalidStoredMetadata)?;
    let byte_length = i64::try_from(segment.byte_length)
        .map_err(|_| RepositoryImportError::InvalidStoredMetadata)?;
    let object_count = i32::try_from(segment.objects.len())
        .map_err(|_| RepositoryImportError::InvalidStoredMetadata)?;
    transaction
        .execute(
            "INSERT INTO import_segments \
             (repository_id, import_attempt_id, position, segment_id, object_key, \
              format_version, byte_length, checksum, object_count) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
            &[
                &repository_id,
                &attempt_id,
                &database_position,
                &segment_id,
                &segment.object_key,
                &i16::try_from(segment.format_version)
                    .map_err(|_| RepositoryImportError::UnsupportedSegmentFormat)?,
                &byte_length,
                &segment.checksum.as_slice(),
                &object_count,
            ],
        )
        .await?;
    insert_import_objects(
        transaction,
        repository_id,
        attempt_id,
        database_position,
        &segment.objects,
    )
    .await?;
    let receipt = ImportSegmentReceipt {
        position,
        checksum: segment.checksum,
        byte_length: segment.byte_length,
        object_count: segment.objects.len(),
    };
    Ok(receipt)
}

fn validate_segment(
    repository_id: Uuid,
    attempt_id: Uuid,
    position: u16,
    segment: &ImportSegment,
) -> Result<(), RepositoryImportError> {
    validate_maximum(
        "segment position",
        u64::from(position),
        u64::try_from(MAX_IMPORT_SEGMENTS - 1).unwrap_or(u64::MAX),
    )?;
    if segment.object_key != import_segment_object_key(repository_id, attempt_id, position) {
        return Err(RepositoryImportError::InvalidObjectKey);
    }
    if segment.format_version != SEGMENT_FORMAT_VERSION {
        return Err(RepositoryImportError::UnsupportedSegmentFormat);
    }
    if segment.byte_length == 0 {
        return Err(RepositoryImportError::LimitExceeded {
            field: "segment byte length",
            actual: 0,
            maximum: MAX_SEGMENT_BYTES,
        });
    }
    validate_maximum(
        "segment byte length",
        segment.byte_length,
        MAX_SEGMENT_BYTES,
    )?;
    if segment.objects.is_empty() {
        return Err(RepositoryImportError::LimitExceeded {
            field: "segment object count",
            actual: 0,
            maximum: u64::try_from(MAX_SEGMENT_OBJECTS).unwrap_or(u64::MAX),
        });
    }
    validate_maximum(
        "segment object count",
        u64::try_from(segment.objects.len()).unwrap_or(u64::MAX),
        u64::try_from(MAX_SEGMENT_OBJECTS).unwrap_or(u64::MAX),
    )?;
    let mut object_ids = HashSet::with_capacity(segment.objects.len());
    for object in &segment.objects {
        if !object_ids.insert(object.id) {
            return Err(RepositoryImportError::DuplicateObject);
        }
        validate_maximum(
            "object byte length",
            object.byte_length,
            MAX_GIT_OBJECT_BYTES,
        )?;
        if object
            .byte_offset
            .checked_add(object.byte_length)
            .is_none_or(|end| end > segment.byte_length)
        {
            return Err(RepositoryImportError::InvalidObjectRange);
        }
    }
    Ok(())
}

async fn enforce_aggregate_segment_limits(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    attempt_id: Uuid,
    segment: &ImportSegment,
) -> Result<(), RepositoryImportError> {
    let row = transaction
        .query_one(
            "SELECT COALESCE(SUM(byte_length), 0)::BIGINT, \
                    COALESCE(SUM(object_count), 0)::BIGINT \
             FROM import_segments \
             WHERE repository_id = $1 AND import_attempt_id = $2",
            &[&repository_id, &attempt_id],
        )
        .await?;
    let staged_bytes = u64::try_from(row.try_get::<_, i64>(0)?)
        .map_err(|_| RepositoryImportError::InvalidStoredMetadata)?;
    let staged_objects = u64::try_from(row.try_get::<_, i64>(1)?)
        .map_err(|_| RepositoryImportError::InvalidStoredMetadata)?;
    validate_maximum(
        "aggregate segment bytes",
        staged_bytes.saturating_add(segment.byte_length),
        MAX_IMPORT_BYTES,
    )?;
    validate_maximum(
        "aggregate object count",
        staged_objects.saturating_add(u64::try_from(segment.objects.len()).unwrap_or(u64::MAX)),
        u64::try_from(MAX_IMPORT_OBJECTS).unwrap_or(u64::MAX),
    )
}

async fn insert_import_objects(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    attempt_id: Uuid,
    position: i16,
    objects: &[ObjectPublication],
) -> Result<(), RepositoryImportError> {
    let object_ids = objects
        .iter()
        .map(|object| object.id.as_bytes().as_slice())
        .collect::<Vec<_>>();
    let offsets = objects
        .iter()
        .map(|object| i64::try_from(object.byte_offset))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| RepositoryImportError::InvalidStoredMetadata)?;
    let lengths = objects
        .iter()
        .map(|object| i64::try_from(object.byte_length))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| RepositoryImportError::InvalidStoredMetadata)?;
    let kinds = objects.iter().map(database_object_kind).collect::<Vec<_>>();
    transaction
        .execute(
            "INSERT INTO import_objects \
             (repository_id, import_attempt_id, segment_position, object_format, \
              object_id, byte_offset, byte_length, object_kind) \
             SELECT $1, $2, $3, 'sha1', object_id, byte_offset, byte_length, object_kind \
             FROM UNNEST($4::BYTEA[], $5::BIGINT[], $6::BIGINT[], $7::TEXT[]) \
             AS objects(object_id, byte_offset, byte_length, object_kind)",
            &[
                &repository_id,
                &attempt_id,
                &position,
                &object_ids,
                &offsets,
                &lengths,
                &kinds,
            ],
        )
        .await?;
    Ok(())
}

const fn database_object_kind(object: &ObjectPublication) -> &'static str {
    match object.kind {
        GitObjectKind::Blob => "blob",
        GitObjectKind::Tree => "tree",
        GitObjectKind::Commit => "commit",
        GitObjectKind::Tag => "tag",
    }
}
