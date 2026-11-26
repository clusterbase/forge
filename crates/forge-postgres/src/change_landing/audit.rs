use tokio_postgres::{Client, GenericClient};
use uuid::Uuid;

use super::{LandChangeCommand, LandChangeError};
use crate::audit_history::{
    AcceptedRepositoryAudit, RejectedRepositoryAudit, record_accepted_audit_event,
    record_rejected_audit_event,
};

/// Returns the stable audit reason for a rejected landing, if the failure is semantic.
#[must_use]
pub const fn rejection_reason(error: &LandChangeError) -> Option<&'static str> {
    match error {
        LandChangeError::PermissionDenied => Some("permission_denied"),
        LandChangeError::NotFound => Some("not_found"),
        LandChangeError::IdempotencyConflict => Some("idempotency_conflict"),
        LandChangeError::NotOpen => Some("not_open"),
        LandChangeError::DependenciesNotLanded => Some("dependencies_not_landed"),
        LandChangeError::SliceCannotLand => Some("slice_cannot_land"),
        LandChangeError::RequiredSlicesNotApproved => Some("required_slices_not_approved"),
        LandChangeError::ProtectedRefReviewRequired => Some("protected_ref_review_required"),
        LandChangeError::StaleSlices => Some("stale_slices"),
        LandChangeError::NonDefaultBase => Some("non_default_base"),
        LandChangeError::StaleRevision => Some("stale_revision"),
        LandChangeError::InvalidNumber => Some("invalid_number"),
        LandChangeError::Publication(_)
        | LandChangeError::InvalidStoredMetadata
        | LandChangeError::Database(_) => None,
    }
}

/// Records one accepted landing attempt after an idempotent service replay.
///
/// # Errors
///
/// Returns an error when the audit event cannot be persisted.
pub async fn record_accepted(
    database: &(impl GenericClient + Sync),
    repository_id: Uuid,
    command: &LandChangeCommand<'_>,
) -> Result<(), tokio_postgres::Error> {
    record_accepted_audit_event(
        database,
        &AcceptedRepositoryAudit {
            repository_id,
            actor_id: command.actor_id,
            operation: forge_core::RepositoryAuditOperation::LandChange,
            target: &format!("!{}", command.number),
            idempotency_key: Some(command.idempotency_key),
        },
    )
    .await
}

/// Records one semantic landing rejection that occurred before the landing transaction.
///
/// # Errors
///
/// Returns an error when the audit event cannot be persisted.
pub async fn record_rejected(
    client: &Client,
    command: &LandChangeCommand<'_>,
    reason: &str,
) -> Result<(), tokio_postgres::Error> {
    record_rejected_audit_event(
        client,
        &RejectedRepositoryAudit {
            actor_id: command.actor_id,
            owner: command.owner,
            repository: command.repository,
            operation: forge_core::RepositoryAuditOperation::LandChange,
            target: &format!("!{}", command.number),
            reason,
            idempotency_key: Some(command.idempotency_key),
        },
    )
    .await
}
