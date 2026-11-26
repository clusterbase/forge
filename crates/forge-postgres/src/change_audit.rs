use forge_core::RepositoryAuditOperation;
use tokio_postgres::Transaction;

use crate::{
    audit_history::{AcceptedRepositoryAudit, record_accepted_audit_event},
    changes::{CreateChangeCommand, CreateChangeError},
};

pub(crate) const fn rejection_reason(error: &CreateChangeError) -> Option<&'static str> {
    match error {
        CreateChangeError::PermissionDenied => Some("permission_denied"),
        CreateChangeError::IdempotencyConflict => Some("idempotency_conflict"),
        CreateChangeError::BaseNotFound => Some("base_not_found"),
        CreateChangeError::HeadNotFound => Some("head_not_found"),
        CreateChangeError::EmptyRevision => Some("empty_revision"),
        CreateChangeError::IssueNotFound => Some("issue_not_found"),
        CreateChangeError::DuplicateIssue => Some("duplicate_issue"),
        CreateChangeError::TooManyIssueLinks => Some("too_many_issue_links"),
        CreateChangeError::InvalidBranch => Some("invalid_branch"),
        CreateChangeError::InvalidIssueNumber => Some("invalid_issue_number"),
        CreateChangeError::InvalidStoredMetadata | CreateChangeError::Database(_) => None,
    }
}

pub(crate) async fn record_accepted(
    transaction: &Transaction<'_>,
    repository_id: uuid::Uuid,
    command: &CreateChangeCommand<'_>,
    number: u64,
) -> Result<(), tokio_postgres::Error> {
    record_accepted_audit_event(
        transaction,
        &AcceptedRepositoryAudit {
            repository_id,
            actor_id: command.actor_id,
            operation: RepositoryAuditOperation::CreateChange,
            target: &format!("!{number}"),
            idempotency_key: Some(command.idempotency_key),
        },
    )
    .await
}
