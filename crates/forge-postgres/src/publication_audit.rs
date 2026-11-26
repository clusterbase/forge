use tokio_postgres::Client;

use crate::{
    audit_history::{
        AcceptedRepositoryAudit, RejectedRepositoryIdAudit, record_accepted_audit_event,
        record_rejected_audit_event_by_id,
    },
    publication::{PublicationError, PublishRefOnlyBatch, PublishRefUpdate},
};

pub(crate) async fn record_rejected(
    client: &mut Client,
    repository_id: uuid::Uuid,
    attempt_id: uuid::Uuid,
    actor_id: Option<uuid::Uuid>,
    updates: &[PublishRefUpdate],
    reason: Option<&str>,
) -> Result<(), tokio_postgres::Error> {
    let (Some(actor_id), Some(reason)) = (actor_id, reason) else {
        return Ok(());
    };
    let transaction = client.transaction().await?;
    if updates.is_empty() {
        record_rejected_audit_event_by_id(
            &transaction,
            &RejectedRepositoryIdAudit {
                repository_id,
                actor_id,
                operation: forge_core::RepositoryAuditOperation::PublishRefs,
                target: "refs",
                reason,
                idempotency_key: Some(attempt_id),
            },
        )
        .await?;
    } else {
        for update in updates {
            record_rejected_audit_event_by_id(
                &transaction,
                &RejectedRepositoryIdAudit {
                    repository_id,
                    actor_id,
                    operation: forge_core::RepositoryAuditOperation::PublishRefs,
                    target: update.ref_name.as_str(),
                    reason,
                    idempotency_key: Some(attempt_id),
                },
            )
            .await?;
        }
    }
    transaction.commit().await
}

pub(crate) const fn rejection_reason(error: &PublicationError) -> Option<&'static str> {
    match error {
        PublicationError::RefConflict => Some("ref_conflict"),
        PublicationError::ProtectedRef => Some("protected_ref"),
        PublicationError::RefUpdateCount { .. } => Some("invalid_ref_update_count"),
        PublicationError::DuplicateRef => Some("duplicate_ref"),
        PublicationError::InvalidRefTransition => Some("invalid_ref_transition"),
        PublicationError::RepositoryNotFound => Some("repository_not_found"),
        PublicationError::AttemptNotActive => Some("attempt_not_active"),
        PublicationError::MetadataLimitExceeded { .. } => Some("metadata_limit_exceeded"),
        PublicationError::InvalidObjectRange { .. } => Some("invalid_object_range"),
        PublicationError::UnsupportedSegmentFormat { .. } => Some("unsupported_segment_format"),
        PublicationError::ObjectKeyOutsideAttempt => Some("object_key_outside_attempt"),
        PublicationError::ObjectKeyNotProtected => Some("object_key_not_protected"),
        PublicationError::Database(_) => None,
    }
}

/// Records one accepted event per ref for an authenticated idempotent publication replay.
///
/// # Errors
///
/// Returns an error when the audit transaction cannot be committed.
pub async fn record_accepted_publication_replay(
    client: &mut Client,
    publication: &PublishRefOnlyBatch,
) -> Result<(), tokio_postgres::Error> {
    let Some(actor_id) = publication.receipt_actor_id else {
        return Ok(());
    };
    let transaction = client.transaction().await?;
    for update in &publication.updates {
        record_accepted_audit_event(
            &transaction,
            &AcceptedRepositoryAudit {
                repository_id: publication.repository_id,
                actor_id,
                operation: forge_core::RepositoryAuditOperation::PublishRefs,
                target: update.ref_name.as_str(),
                idempotency_key: Some(publication.attempt_id),
            },
        )
        .await?;
    }
    transaction.commit().await
}

/// Records one rejected event for an authenticated publication attempt.
///
/// # Errors
///
/// Returns an error when the audit event cannot be persisted.
pub async fn record_rejected_publication_attempt(
    client: &mut Client,
    publication: &PublishRefOnlyBatch,
    reason: &str,
) -> Result<(), tokio_postgres::Error> {
    record_rejected(
        client,
        publication.repository_id,
        publication.attempt_id,
        publication.receipt_actor_id,
        &publication.updates,
        Some(reason),
    )
    .await
}
