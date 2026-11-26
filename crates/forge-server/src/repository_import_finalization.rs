use std::collections::{HashMap, HashSet, VecDeque};

use forge_core::GitObjectKind;
use forge_objects::{GitObject, ObjectStoreError, SegmentError, validate_segment};
use forge_postgres::{
    RepositoryImportError, SealedImportObject, SealedRepositoryImport,
    fail_sealed_repository_import, publish_repository_import, seal_repository_import,
};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::Mutex;
use tokio_postgres::Client;
use uuid::Uuid;

use crate::storage::ImmutableStore;

pub(crate) struct FinalizeImport {
    pub(crate) actor_id: Uuid,
    pub(crate) repository_id: Uuid,
    pub(crate) attempt_id: Uuid,
    pub(crate) expected_segments: usize,
    pub(crate) expected_ref_pages: usize,
}

/// Failure to validate and atomically publish a repository import.
#[derive(Debug, Error)]
pub(crate) enum ImportFinalizationError {
    #[error(transparent)]
    Import(#[from] RepositoryImportError),
    #[error(transparent)]
    Store(#[from] ObjectStoreError),
    #[error(transparent)]
    Segment(#[from] SegmentError),
    #[error("sealed import segment checksum does not match immutable bytes")]
    SegmentChecksumMismatch,
    #[error("sealed import catalog does not match immutable segment contents")]
    CatalogMismatch,
    #[error("Git object graph references a missing or incorrectly typed object")]
    InvalidGraph,
    #[error("final refs omit the default branch or target an invalid object kind")]
    InvalidRefs,
}

pub(crate) async fn finalize_repository_import<S: ImmutableStore>(
    database: &Mutex<Client>,
    authority: &S,
    command: &FinalizeImport,
) -> Result<i64, ImportFinalizationError> {
    let manifest = {
        let mut database = database.lock().await;
        seal_repository_import(
            &mut database,
            command.actor_id,
            command.repository_id,
            command.attempt_id,
            command.expected_segments,
            command.expected_ref_pages,
        )
        .await?
    };
    if let Err(error) = validate_manifest(authority, &manifest).await {
        if !matches!(
            error,
            ImportFinalizationError::Store(ObjectStoreError::Request(_))
        ) {
            let mut database = database.lock().await;
            fail_sealed_repository_import(
                &mut database,
                command.actor_id,
                command.repository_id,
                command.attempt_id,
            )
            .await?;
        }
        return Err(error);
    }
    let mut database = database.lock().await;
    publish_repository_import(
        &mut database,
        command.actor_id,
        command.repository_id,
        command.attempt_id,
    )
    .await
    .map_err(Into::into)
}

async fn validate_manifest<S: ImmutableStore>(
    authority: &S,
    manifest: &SealedRepositoryImport,
) -> Result<(), ImportFinalizationError> {
    let kinds = manifest
        .objects
        .iter()
        .map(|object| (object.id, object.kind))
        .collect::<HashMap<_, _>>();
    if kinds.len() != manifest.objects.len() {
        return Err(ImportFinalizationError::CatalogMismatch);
    }
    let expected = manifest
        .objects
        .iter()
        .map(|object| (object.id, object))
        .collect::<HashMap<_, _>>();
    let mut seen = HashSet::with_capacity(expected.len());
    let mut edges = HashMap::with_capacity(expected.len());
    for (position, segment) in manifest.segments.iter().enumerate() {
        let maximum = usize::try_from(segment.byte_length)
            .map_err(|_| ImportFinalizationError::CatalogMismatch)?;
        let bytes = authority.read(&segment.object_key, maximum).await?;
        if Sha256::digest(&bytes).as_slice() != segment.checksum {
            return Err(ImportFinalizationError::SegmentChecksumMismatch);
        }
        let index = validate_segment(&bytes)?;
        for location in index.locations() {
            let expected_object = expected
                .get(location.id())
                .ok_or(ImportFinalizationError::CatalogMismatch)?;
            if !metadata_matches(position, location, expected_object)
                || !seen.insert(*location.id())
            {
                return Err(ImportFinalizationError::CatalogMismatch);
            }
            let range = location.range();
            let start = usize::try_from(range.start)
                .map_err(|_| ImportFinalizationError::CatalogMismatch)?;
            let end =
                usize::try_from(range.end).map_err(|_| ImportFinalizationError::CatalogMismatch)?;
            let object = GitObject::new(
                location.kind(),
                bytes
                    .get(start..end)
                    .ok_or(ImportFinalizationError::CatalogMismatch)?
                    .to_vec(),
            )?;
            let references = object.references();
            if references
                .iter()
                .any(|reference| kinds.get(&reference.id()).copied() != Some(reference.kind()))
            {
                return Err(ImportFinalizationError::InvalidGraph);
            }
            edges.insert(
                *location.id(),
                references.iter().map(|reference| reference.id()).collect(),
            );
        }
    }
    if seen.len() != expected.len() {
        return Err(ImportFinalizationError::CatalogMismatch);
    }
    validate_refs_and_reachability(manifest, &kinds, &edges)
}

fn validate_refs_and_reachability(
    manifest: &SealedRepositoryImport,
    kinds: &HashMap<forge_core::GitObjectId, GitObjectKind>,
    edges: &HashMap<forge_core::GitObjectId, Vec<forge_core::GitObjectId>>,
) -> Result<(), ImportFinalizationError> {
    let default_present = manifest
        .refs
        .iter()
        .any(|reference| reference.name == manifest.default_ref);
    let refs_valid = manifest.refs.iter().all(|reference| {
        kinds.get(&reference.object_id).is_some_and(|kind| {
            !reference.name.as_str().starts_with("refs/heads/") || *kind == GitObjectKind::Commit
        })
    });
    if !manifest.default_ref.as_str().starts_with("refs/heads/") || !default_present || !refs_valid
    {
        return Err(ImportFinalizationError::InvalidRefs);
    }
    let roots = manifest
        .refs
        .iter()
        .map(|reference| reference.object_id)
        .collect::<Vec<_>>();
    all_objects_reachable(edges, &roots)
        .then_some(())
        .ok_or(ImportFinalizationError::InvalidGraph)
}

fn all_objects_reachable(
    edges: &HashMap<forge_core::GitObjectId, Vec<forge_core::GitObjectId>>,
    roots: &[forge_core::GitObjectId],
) -> bool {
    let mut reachable = HashSet::with_capacity(edges.len());
    let mut pending = VecDeque::from(roots.to_vec());
    while let Some(id) = pending.pop_front() {
        if !reachable.insert(id) {
            continue;
        }
        let Some(references) = edges.get(&id) else {
            return false;
        };
        pending.extend(references);
    }
    reachable.len() == edges.len()
}

fn metadata_matches(
    position: usize,
    location: &forge_objects::ObjectLocation,
    expected: &SealedImportObject,
) -> bool {
    usize::from(expected.segment_position) == position
        && expected.kind == location.kind()
        && expected.byte_offset == location.range().start
        && expected.byte_length == location.len()
}

#[cfg(test)]
mod tests {
    use forge_core::GitObjectId;

    use super::all_objects_reachable;

    #[test]
    fn complete_import_rejects_objects_unreachable_from_final_refs() {
        let root = GitObjectId::from_sha1([1; 20]);
        let child = GitObjectId::from_sha1([2; 20]);
        let unreachable = GitObjectId::from_sha1([3; 20]);
        let edges = std::collections::HashMap::from([
            (root, vec![child]),
            (child, Vec::new()),
            (unreachable, Vec::new()),
        ]);

        assert!(!all_objects_reachable(&edges, &[root]));
        assert!(all_objects_reachable(&edges, &[root, unreachable]));
    }
}
