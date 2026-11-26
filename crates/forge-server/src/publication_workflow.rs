use std::{collections::HashMap, future::Future, time::Duration};

use forge_core::{
    GitObjectId, GitObjectKind, MAX_ATOMIC_REF_UPDATES, MAX_EXTERNAL_GRAPH_REFERENCES,
    SEGMENT_FORMAT_VERSION,
};
use forge_objects::{
    GitObject, ImmutableObjectStore, ObjectStoreError, SegmentError, encode_segment,
    validate_segment,
};
use forge_postgres::{
    ObjectLookupError, ObjectPublication, PUBLICATION_LEASE_SECONDS, PublicationAttemptError,
    PublicationAttemptStart, PublicationError, PublicationReceipt, PublishBatch,
    PublishRefOnlyBatch, PublishRefUpdate, PublishSegment, fail_publication_attempt,
    find_published_object_kinds, protect_publication_upload, publish_batch, publish_ref_only_batch,
    record_accepted_publication_replay, record_rejected_publication_attempt,
    renew_publication_attempt, start_publication_attempt,
};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio_postgres::Client;
use uuid::Uuid;

use crate::publication_observability::{PublicationContext, PublicationStage, observe};
use crate::storage::ImmutableStore;

#[cfg(test)]
mod audit_tests;

const PUBLICATION_OPERATION_TIMEOUT_SECONDS: i64 = PUBLICATION_LEASE_SECONDS - 60;
const _: () = assert!(PUBLICATION_OPERATION_TIMEOUT_SECONDS > 0);
const PUBLICATION_OPERATION_TIMEOUT: Duration =
    Duration::from_secs(PUBLICATION_OPERATION_TIMEOUT_SECONDS.unsigned_abs());

/// One bounded atomic publication request after Git object validation.
#[derive(Debug)]
pub struct PublishObjects {
    /// Repository receiving the new generation.
    pub repository_id: Uuid,
    /// Caller-supplied idempotency identity for the publication attempt.
    pub attempt_id: Uuid,
    /// Authenticated Git actor receiving a durable receipt, when requested.
    pub receipt_actor_id: Option<Uuid>,
    /// Identity of the immutable segment created by this request.
    pub segment_id: Uuid,
    /// Ref updates committed together.
    pub updates: Vec<PublishRefUpdate>,
    /// Validated objects encoded into the immutable segment.
    pub objects: Vec<GitObject>,
}

/// Failure to complete the durable publication workflow.
#[derive(Debug, Error)]
pub enum PublicationWorkflowError {
    /// The publication-attempt lifecycle rejected a transition.
    #[error("publication attempt failed: {0}")]
    Attempt(#[from] PublicationAttemptError),
    /// Segment encoding or read-back validation failed.
    #[error("segment validation failed: {0}")]
    Segment(#[from] SegmentError),
    /// Immutable storage rejected an operation.
    #[error("immutable storage failed: {0}")]
    Store(#[from] ObjectStoreError),
    /// An immutable storage operation exceeded the active lease's fixed budget.
    #[error("immutable storage operation exceeded the publication lease budget")]
    ObjectOperationTimedOut,
    /// The transactional catalog and ref publication failed.
    #[error("publication transaction failed: {0}")]
    Publication(#[from] PublicationError),
    /// A semantic publication result could not be durably audited.
    #[error("publication audit failed: {0}")]
    Audit(#[source] tokio_postgres::Error),
    /// The published catalog could not be consulted during graph validation.
    #[error("published-object lookup failed: {0}")]
    ObjectLookup(#[from] ObjectLookupError),
    /// The object store returned bytes other than the segment just uploaded.
    #[error("immutable segment read-back differed from the uploaded bytes")]
    ReadBackMismatch,
    /// A ref target was neither submitted nor already durable in the repository.
    #[error("ref target {object_id} is not available in the repository")]
    RefTargetUnavailable {
        /// Missing repository-local object ID.
        object_id: GitObjectId,
    },
    /// A repository-local object reference was neither submitted nor published.
    #[error("Git graph references missing object {object_id}")]
    MissingGraphObject {
        /// Missing repository-local object ID.
        object_id: GitObjectId,
    },
    /// A reference resolved to an object of the wrong Git kind.
    #[error("Git graph expected {object_id} to be {expected:?}, but found {actual:?}")]
    GraphObjectKind {
        /// Referenced object ID.
        object_id: GitObjectId,
        /// Kind required by the referring object.
        expected: GitObjectKind,
        /// Kind supplied or already published.
        actual: GitObjectKind,
    },
    /// The command requires more graph references than one publication permits.
    #[error("Git graph reference count {actual} exceeds maximum {maximum}")]
    TooManyExternalGraphReferences {
        /// Unique external references supplied by the command.
        actual: usize,
        /// Maximum accepted unique external references.
        maximum: usize,
    },
    /// An encoded input object was absent from its validated segment index.
    #[error("validated segment index omitted an encoded object")]
    CatalogMismatch,
    /// The primary failure was preserved when terminal attempt cleanup also failed.
    #[error("{primary}; marking the publication attempt failed also failed: {cleanup}")]
    Cleanup {
        /// Failure at the publication durability boundary.
        #[source]
        primary: Box<Self>,
        /// Failure while making the attempt terminal.
        cleanup: PublicationAttemptError,
    },
}

/// Coordinates immutable upload, durable verification, and atomic ref publication.
pub struct PublicationCoordinator<'a> {
    authority: &'a ImmutableObjectStore,
}

impl<'a> PublicationCoordinator<'a> {
    /// Creates a coordinator over the authoritative object store.
    #[must_use]
    pub const fn new(authority: &'a ImmutableObjectStore) -> Self {
        Self { authority }
    }

    /// Publishes one validated object set and atomic ref-update batch.
    ///
    /// # Errors
    ///
    /// Returns the failed durability stage. Attempts that started but did not
    /// publish are transitioned to terminal failure before returning.
    pub async fn publish(
        &self,
        client: &mut Client,
        publication: PublishObjects,
    ) -> Result<PublicationReceipt, PublicationWorkflowError> {
        publish_with_store(client, self.authority, publication).await
    }
}

pub(crate) async fn publish_with_store<S: ImmutableStore>(
    client: &mut Client,
    authority: &S,
    publication: PublishObjects,
) -> Result<PublicationReceipt, PublicationWorkflowError> {
    publish_with_store_timeout(
        client,
        authority,
        publication,
        PUBLICATION_OPERATION_TIMEOUT,
    )
    .await
}

async fn publish_with_store_timeout<S: ImmutableStore>(
    client: &mut Client,
    authority: &S,
    publication: PublishObjects,
    operation_timeout: Duration,
) -> Result<PublicationReceipt, PublicationWorkflowError> {
    let audit = audit_command(&publication);
    if let Err(error) = validate_ref_updates(&publication.updates) {
        let reason = match &error {
            PublicationWorkflowError::Publication(PublicationError::RefUpdateCount { .. }) => {
                "invalid_ref_update_count"
            }
            PublicationWorkflowError::Publication(PublicationError::DuplicateRef) => {
                "duplicate_ref"
            }
            PublicationWorkflowError::Publication(PublicationError::InvalidRefTransition) => {
                "invalid_ref_transition"
            }
            _ => unreachable!("ref validation has three fixed failures"),
        };
        audit_rejection(client, &audit, reason).await?;
        return Err(error);
    }
    let repository_id = publication.repository_id;
    let attempt_id = publication.attempt_id;
    let context = PublicationContext::new(repository_id, attempt_id, publication.segment_id);
    let checksum = command_checksum(&publication);
    let attempt = match observe(
        context,
        PublicationStage::Attempt,
        start_publication_attempt(client, repository_id, attempt_id, checksum),
    )
    .await
    {
        Ok(PublicationAttemptStart::Started(attempt)) => attempt,
        Ok(PublicationAttemptStart::Published(receipt)) => {
            record_accepted_publication_replay(client, &audit)
                .await
                .map_err(PublicationWorkflowError::Audit)?;
            return Ok(receipt);
        }
        Err(error) => {
            let error = PublicationWorkflowError::Attempt(error);
            if let Some(reason) = workflow_rejection_reason(&error) {
                audit_rejection(client, &audit, reason).await?;
            }
            return Err(error);
        }
    };
    match publish_started_attempt(
        client,
        authority,
        publication,
        attempt.upload_key_prefix(),
        context,
        operation_timeout,
    )
    .await
    {
        Ok(receipt) => Ok(receipt),
        Err(primary) => {
            let reason = workflow_rejection_reason(&primary);
            let result = match fail_publication_attempt(client, repository_id, attempt_id).await {
                Ok(()) => Err(primary),
                Err(cleanup) => Err(PublicationWorkflowError::Cleanup {
                    primary: Box::new(primary),
                    cleanup,
                }),
            };
            if let Some(reason) = reason {
                audit_rejection(client, &audit, reason).await?;
            }
            result
        }
    }
}

fn audit_command(publication: &PublishObjects) -> PublishRefOnlyBatch {
    PublishRefOnlyBatch {
        repository_id: publication.repository_id,
        attempt_id: publication.attempt_id,
        receipt_actor_id: publication.receipt_actor_id,
        updates: publication.updates.clone(),
    }
}

async fn audit_rejection(
    client: &mut Client,
    publication: &PublishRefOnlyBatch,
    reason: &str,
) -> Result<(), PublicationWorkflowError> {
    record_rejected_publication_attempt(client, publication, reason)
        .await
        .map_err(PublicationWorkflowError::Audit)
}

const fn workflow_rejection_reason(error: &PublicationWorkflowError) -> Option<&'static str> {
    match error {
        PublicationWorkflowError::Attempt(PublicationAttemptError::RepositoryNotFound) => {
            Some("repository_not_found")
        }
        PublicationWorkflowError::Attempt(PublicationAttemptError::AttemptNotActive) => {
            Some("attempt_not_active")
        }
        PublicationWorkflowError::Attempt(PublicationAttemptError::AttemptInProgress) => {
            Some("attempt_in_progress")
        }
        PublicationWorkflowError::Attempt(PublicationAttemptError::AttemptConflict) => {
            Some("attempt_conflict")
        }
        PublicationWorkflowError::Attempt(PublicationAttemptError::InvalidUploadKey) => {
            Some("invalid_upload_key")
        }
        PublicationWorkflowError::Segment(_) => Some("invalid_segment"),
        PublicationWorkflowError::RefTargetUnavailable { .. } => Some("ref_target_unavailable"),
        PublicationWorkflowError::MissingGraphObject { .. } => Some("missing_graph_object"),
        PublicationWorkflowError::GraphObjectKind { .. } => Some("graph_object_kind"),
        PublicationWorkflowError::TooManyExternalGraphReferences { .. } => {
            Some("too_many_graph_references")
        }
        PublicationWorkflowError::Attempt(
            PublicationAttemptError::Database(_)
            | PublicationAttemptError::MaintenanceLimitExceeded { .. },
        )
        | PublicationWorkflowError::Store(_)
        | PublicationWorkflowError::ObjectOperationTimedOut
        | PublicationWorkflowError::Publication(_)
        | PublicationWorkflowError::Audit(_)
        | PublicationWorkflowError::ObjectLookup(_)
        | PublicationWorkflowError::ReadBackMismatch
        | PublicationWorkflowError::CatalogMismatch
        | PublicationWorkflowError::Cleanup { .. } => None,
    }
}

fn validate_ref_updates(updates: &[PublishRefUpdate]) -> Result<(), PublicationWorkflowError> {
    if updates.is_empty() || updates.len() > MAX_ATOMIC_REF_UPDATES {
        return Err(PublicationError::RefUpdateCount {
            actual: updates.len(),
            maximum: MAX_ATOMIC_REF_UPDATES,
        }
        .into());
    }
    if updates
        .iter()
        .any(|update| update.expected_object_id.is_none() && update.new_object_id.is_none())
    {
        return Err(PublicationError::InvalidRefTransition.into());
    }
    let mut names = std::collections::HashSet::with_capacity(updates.len());
    if updates
        .iter()
        .any(|update| !names.insert(update.ref_name.as_str()))
    {
        return Err(PublicationError::DuplicateRef.into());
    }
    Ok(())
}

async fn publish_started_attempt<S: ImmutableStore>(
    client: &mut Client,
    authority: &S,
    publication: PublishObjects,
    upload_key_prefix: &str,
    context: PublicationContext,
    operation_timeout: Duration,
) -> Result<PublicationReceipt, PublicationWorkflowError> {
    let PublishObjects {
        repository_id,
        attempt_id,
        receipt_actor_id,
        segment_id,
        updates,
        objects,
    } = publication;
    let segment_bytes = observe(context, PublicationStage::Validation, async {
        verify_update_targets(client, repository_id, &updates, &objects).await?;
        verify_graph_references(client, repository_id, &objects).await?;
        if objects.is_empty() {
            Ok::<_, PublicationWorkflowError>(None)
        } else {
            Ok(Some(encode_segment(&objects)?.into_bytes()))
        }
    })
    .await?;
    let Some(segment_bytes) = segment_bytes else {
        return commit_ref_only(
            client,
            context,
            repository_id,
            attempt_id,
            receipt_actor_id,
            updates,
        )
        .await;
    };
    let object_key = format!("{upload_key_prefix}segments/{segment_id}");
    observe(
        context,
        PublicationStage::Protection,
        protect_publication_upload(client, repository_id, attempt_id, &object_key),
    )
    .await?;
    let checksum = observe(
        context,
        PublicationStage::Upload,
        await_object_store(
            operation_timeout,
            authority.create(&object_key, segment_bytes.clone()),
        ),
    )
    .await?;
    let object_publications = observe(context, PublicationStage::Verification, async {
        renew_publication_attempt(client, repository_id, attempt_id).await?;
        let read_back = await_object_store(
            operation_timeout,
            authority.read(&object_key, segment_bytes.len()),
        )
        .await?;
        renew_publication_attempt(client, repository_id, attempt_id).await?;
        if read_back != segment_bytes {
            return Err(PublicationWorkflowError::ReadBackMismatch);
        }
        let index = validate_segment(&read_back)?;
        catalog_objects(&objects, &index)
    })
    .await?;
    let command = PublishBatch {
        repository_id,
        attempt_id,
        receipt_actor_id,
        updates,
        segment: PublishSegment {
            id: segment_id,
            object_key,
            format_version: SEGMENT_FORMAT_VERSION,
            byte_length: u64::try_from(segment_bytes.len()).unwrap_or(u64::MAX),
            checksum,
            objects: object_publications,
        },
    };
    observe(context, PublicationStage::Commit, async {
        publish_batch(client, &command).await.map_err(Into::into)
    })
    .await
}

async fn commit_ref_only(
    client: &mut Client,
    context: PublicationContext,
    repository_id: Uuid,
    attempt_id: Uuid,
    receipt_actor_id: Option<Uuid>,
    updates: Vec<PublishRefUpdate>,
) -> Result<PublicationReceipt, PublicationWorkflowError> {
    let command = PublishRefOnlyBatch {
        repository_id,
        attempt_id,
        receipt_actor_id,
        updates,
    };
    observe(context, PublicationStage::Commit, async {
        publish_ref_only_batch(client, &command)
            .await
            .map_err(Into::into)
    })
    .await
}

async fn verify_update_targets(
    client: &Client,
    repository_id: Uuid,
    updates: &[PublishRefUpdate],
    objects: &[GitObject],
) -> Result<(), PublicationWorkflowError> {
    let incoming = objects
        .iter()
        .map(|object| (*object.id(), object.kind()))
        .collect::<HashMap<_, _>>();
    let external_ids = updates
        .iter()
        .filter_map(|update| update.new_object_id)
        .filter(|object_id| !incoming.contains_key(object_id))
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let published = find_published_object_kinds(client, repository_id, &external_ids)
        .await?
        .into_iter()
        .collect::<HashMap<_, _>>();
    for update in updates {
        let Some(new_object_id) = update.new_object_id else {
            continue;
        };
        let actual = incoming
            .get(&new_object_id)
            .or_else(|| published.get(&new_object_id))
            .copied()
            .ok_or(PublicationWorkflowError::RefTargetUnavailable {
                object_id: new_object_id,
            })?;
        if update.ref_name.as_str().starts_with("refs/heads/") {
            validate_reference_kind(new_object_id, GitObjectKind::Commit, actual)?;
        }
    }
    Ok(())
}

pub(crate) fn catalog_objects(
    objects: &[GitObject],
    index: &forge_objects::SegmentIndex,
) -> Result<Vec<ObjectPublication>, PublicationWorkflowError> {
    objects
        .iter()
        .map(|object| {
            let location = index
                .locate(object.id())
                .ok_or(PublicationWorkflowError::CatalogMismatch)?;
            let range = location.range();
            Ok(ObjectPublication {
                id: *object.id(),
                byte_offset: range.start,
                byte_length: location.len(),
                kind: object.kind(),
            })
        })
        .collect()
}

async fn await_object_store<T>(
    timeout: Duration,
    operation: impl Future<Output = Result<T, ObjectStoreError>>,
) -> Result<T, PublicationWorkflowError> {
    tokio::time::timeout(timeout, operation)
        .await
        .map_err(|_| PublicationWorkflowError::ObjectOperationTimedOut)?
        .map_err(Into::into)
}

async fn verify_graph_references(
    client: &Client,
    repository_id: Uuid,
    objects: &[GitObject],
) -> Result<(), PublicationWorkflowError> {
    let incoming = objects
        .iter()
        .map(|object| (*object.id(), object.kind()))
        .collect::<HashMap<_, _>>();
    let mut external = HashMap::new();
    for reference in objects.iter().flat_map(GitObject::references) {
        if let Some(actual) = incoming.get(&reference.id()) {
            validate_reference_kind(reference.id(), reference.kind(), *actual)?;
            continue;
        }
        if let Some(actual) = external.insert(reference.id(), reference.kind()) {
            validate_reference_kind(reference.id(), reference.kind(), actual)?;
        }
        if external.len() > MAX_EXTERNAL_GRAPH_REFERENCES {
            return Err(PublicationWorkflowError::TooManyExternalGraphReferences {
                actual: external.len(),
                maximum: MAX_EXTERNAL_GRAPH_REFERENCES,
            });
        }
    }
    let ids = external.keys().copied().collect::<Vec<_>>();
    let published = find_published_object_kinds(client, repository_id, &ids)
        .await?
        .into_iter()
        .collect::<HashMap<_, _>>();
    for (object_id, expected) in external {
        let Some(actual) = published.get(&object_id) else {
            return Err(PublicationWorkflowError::MissingGraphObject { object_id });
        };
        validate_reference_kind(object_id, expected, *actual)?;
    }
    Ok(())
}

fn validate_reference_kind(
    object_id: GitObjectId,
    expected: GitObjectKind,
    actual: GitObjectKind,
) -> Result<(), PublicationWorkflowError> {
    if actual == expected {
        Ok(())
    } else {
        Err(PublicationWorkflowError::GraphObjectKind {
            object_id,
            expected,
            actual,
        })
    }
}

fn command_checksum(publication: &PublishObjects) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"forge publication command v4\0");
    hasher.update(publication.segment_id.as_bytes());
    match publication.receipt_actor_id {
        Some(actor_id) => {
            hasher.update([1]);
            hasher.update(actor_id.as_bytes());
        }
        None => hasher.update([0]),
    }
    let mut updates = publication.updates.iter().collect::<Vec<_>>();
    updates.sort_unstable_by_key(|update| update.ref_name.as_str());
    hasher.update(
        u64::try_from(updates.len())
            .unwrap_or(u64::MAX)
            .to_be_bytes(),
    );
    for update in updates {
        hasher.update(
            u64::try_from(update.ref_name.as_str().len())
                .unwrap_or(u64::MAX)
                .to_be_bytes(),
        );
        hasher.update(update.ref_name.as_str().as_bytes());
        match update.expected_object_id {
            Some(expected) => {
                hasher.update([1]);
                hasher.update(expected.as_bytes());
            }
            None => hasher.update([0]),
        }
        match update.new_object_id {
            Some(new) => {
                hasher.update([1]);
                hasher.update(new.as_bytes());
            }
            None => hasher.update([0]),
        }
    }
    let mut objects = publication.objects.iter().collect::<Vec<_>>();
    objects.sort_unstable_by_key(|object| object.id());
    hasher.update(
        u64::try_from(objects.len())
            .unwrap_or(u64::MAX)
            .to_be_bytes(),
    );
    for object in objects {
        hasher.update(object.id().as_bytes());
        hasher.update([object_kind_code(object.kind())]);
    }
    hasher.finalize().into()
}

const fn object_kind_code(kind: GitObjectKind) -> u8 {
    match kind {
        GitObjectKind::Blob => 1,
        GitObjectKind::Tree => 2,
        GitObjectKind::Commit => 3,
        GitObjectKind::Tag => 4,
    }
}

#[cfg(test)]
mod operations_tests;
#[cfg(test)]
mod tests;
