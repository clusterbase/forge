use std::num::NonZeroU16;

use forge_core::{
    ActorHandle, GitRefName, ProtectedRefPolicy, ProtectedRefPolicyError, RepositoryName,
};
use tokio_postgres::{Client, GenericClient, Transaction};
use uuid::Uuid;

use crate::audit_history::{
    AcceptedRepositoryAudit, RejectedRepositoryAudit, record_accepted_audit_event,
    record_rejected_audit_event,
};

/// Inputs for one idempotent protected-ref policy update.
#[derive(Clone, Copy)]
pub struct SetProtectedRefCommand<'a> {
    /// Repository owner updating the policy.
    pub actor_id: Uuid,
    /// Caller-generated identity retained across transport retries.
    pub idempotency_key: Uuid,
    /// Canonical repository owner.
    pub owner: &'a ActorHandle,
    /// Repository name within the owner.
    pub repository: &'a RepositoryName,
    /// Exact published branch to protect or unprotect.
    pub ref_name: &'a GitRefName,
    /// Required approvals, or `None` to remove protection.
    pub required_approvals: Option<NonZeroU16>,
}

/// Failure to update one protected-ref policy.
#[derive(Debug, thiserror::Error)]
pub enum SetProtectedRefError {
    /// The actor does not own the repository.
    #[error("repository ownership is required")]
    PermissionDenied,
    /// The requested ref is not a branch.
    #[error("protected ref must identify a branch")]
    InvalidRef,
    /// The approval threshold exceeds Forge's bound.
    #[error("required approvals exceed the supported limit")]
    TooManyApprovals,
    /// The branch is not currently published.
    #[error("published branch not found")]
    RefNotFound,
    /// Reviewed landing does not yet support the requested branch.
    #[error("only the repository default branch can be protected")]
    NonDefaultRef,
    /// The idempotency key was reused with different input.
    #[error("idempotency key was already used with different input")]
    IdempotencyConflict,
    /// Stored policy metadata violates domain invariants.
    #[error("stored protected-ref policy is invalid")]
    InvalidStoredMetadata,
    /// `PostgreSQL` rejected the operation.
    #[error(transparent)]
    Database(#[from] tokio_postgres::Error),
}

/// Creates, replaces, or removes one exact protected-ref policy.
///
/// The repository row serializes policy changes with publication and landing.
///
/// # Errors
///
/// Returns an error when authorization or policy validation fails, the branch
/// is not published, the idempotency key conflicts, stored metadata is invalid,
/// or `PostgreSQL` rejects the transaction.
pub async fn set_protected_ref(
    client: &mut Client,
    command: &SetProtectedRefCommand<'_>,
) -> Result<Option<ProtectedRefPolicy>, SetProtectedRefError> {
    let result = execute_set_protected_ref(client, command).await;
    if let Err(error) = &result
        && let Some(reason) = rejection_reason(error)
    {
        record_rejected_audit_event(
            client,
            &RejectedRepositoryAudit {
                actor_id: command.actor_id,
                owner: command.owner,
                repository: command.repository,
                operation: forge_core::RepositoryAuditOperation::SetProtectedRef,
                target: command.ref_name.as_str(),
                reason,
                idempotency_key: Some(command.idempotency_key),
            },
        )
        .await?;
    }
    result
}

async fn execute_set_protected_ref(
    client: &mut Client,
    command: &SetProtectedRefCommand<'_>,
) -> Result<Option<ProtectedRefPolicy>, SetProtectedRefError> {
    let requested = requested_policy(command)?;
    let required_approvals = requested
        .as_ref()
        .map(|policy| i16::try_from(policy.required_approvals().get()))
        .transpose()
        .map_err(|_| SetProtectedRefError::TooManyApprovals)?;
    let transaction = client.transaction().await?;
    let (repository_id, default_ref_name) = owned_repository(&transaction, command).await?;
    crate::idempotency::lock_actor_key(&transaction, command.actor_id, command.idempotency_key)
        .await?;
    if let Some(replayed) =
        replay_update(&transaction, command, repository_id, required_approvals).await?
    {
        audit_accepted(&transaction, repository_id, command).await?;
        transaction.commit().await?;
        return Ok(replayed);
    }
    let exists: bool = transaction
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM repository_refs \
             WHERE repository_id = $1 AND name = $2)",
            &[&repository_id, &command.ref_name.as_str()],
        )
        .await?
        .try_get(0)?;
    if !exists {
        return Err(SetProtectedRefError::RefNotFound);
    }
    if requested.is_some() && command.ref_name != &default_ref_name {
        return Err(SetProtectedRefError::NonDefaultRef);
    }
    if let Some(approvals) = required_approvals {
        transaction
            .execute(
                "INSERT INTO protected_refs (repository_id, ref_name, required_approvals) \
                 VALUES ($1, $2, $3) \
                 ON CONFLICT (repository_id, ref_name) DO UPDATE \
                 SET required_approvals = EXCLUDED.required_approvals, \
                     updated_at = CURRENT_TIMESTAMP",
                &[&repository_id, &command.ref_name.as_str(), &approvals],
            )
            .await?;
    } else {
        transaction
            .execute(
                "DELETE FROM protected_refs WHERE repository_id = $1 AND ref_name = $2",
                &[&repository_id, &command.ref_name.as_str()],
            )
            .await?;
    }
    transaction
        .execute(
            "INSERT INTO protected_ref_updates \
             (actor_id, idempotency_key, repository_id, ref_name, required_approvals) \
             VALUES ($1, $2, $3, $4, $5)",
            &[
                &command.actor_id,
                &command.idempotency_key,
                &repository_id,
                &command.ref_name.as_str(),
                &required_approvals,
            ],
        )
        .await?;
    audit_accepted(&transaction, repository_id, command).await?;
    transaction.commit().await?;
    Ok(requested)
}

const fn rejection_reason(error: &SetProtectedRefError) -> Option<&'static str> {
    match error {
        SetProtectedRefError::PermissionDenied => Some("permission_denied"),
        SetProtectedRefError::RefNotFound => Some("ref_not_found"),
        SetProtectedRefError::NonDefaultRef => Some("non_default_ref"),
        SetProtectedRefError::IdempotencyConflict => Some("idempotency_conflict"),
        SetProtectedRefError::InvalidRef => Some("invalid_ref"),
        SetProtectedRefError::TooManyApprovals => Some("too_many_approvals"),
        SetProtectedRefError::InvalidStoredMetadata | SetProtectedRefError::Database(_) => None,
    }
}

async fn audit_accepted(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    command: &SetProtectedRefCommand<'_>,
) -> Result<(), tokio_postgres::Error> {
    record_accepted_audit_event(
        transaction,
        &AcceptedRepositoryAudit {
            repository_id,
            actor_id: command.actor_id,
            operation: forge_core::RepositoryAuditOperation::SetProtectedRef,
            target: command.ref_name.as_str(),
            idempotency_key: Some(command.idempotency_key),
        },
    )
    .await
}

fn requested_policy(
    command: &SetProtectedRefCommand<'_>,
) -> Result<Option<ProtectedRefPolicy>, SetProtectedRefError> {
    let Some(required_approvals) = command.required_approvals else {
        return command
            .ref_name
            .as_str()
            .starts_with("refs/heads/")
            .then_some(None)
            .ok_or(SetProtectedRefError::InvalidRef);
    };
    ProtectedRefPolicy::new(command.ref_name.clone(), required_approvals)
        .map(Some)
        .map_err(|error| match error {
            ProtectedRefPolicyError::NotBranch => SetProtectedRefError::InvalidRef,
            ProtectedRefPolicyError::TooManyApprovals => SetProtectedRefError::TooManyApprovals,
        })
}

async fn owned_repository(
    transaction: &Transaction<'_>,
    command: &SetProtectedRefCommand<'_>,
) -> Result<(Uuid, GitRefName), SetProtectedRefError> {
    let row = transaction
        .query_opt(
            "SELECT repository.id, repository.default_ref_name \
             FROM repositories AS repository \
             JOIN actor_repository_paths AS owner ON owner.id = repository.owner_actor_id \
             WHERE owner.handle = $2 AND repository.name = $3 \
               AND repository.owner_actor_id = $1 FOR UPDATE OF repository",
            &[
                &command.actor_id,
                &command.owner.as_str(),
                &command.repository.as_str(),
            ],
        )
        .await?
        .ok_or(SetProtectedRefError::PermissionDenied)?;
    let default_ref_name = GitRefName::new(row.try_get(1)?)
        .map_err(|_| SetProtectedRefError::InvalidStoredMetadata)?;
    Ok((row.try_get(0)?, default_ref_name))
}

async fn replay_update(
    database: &(impl GenericClient + Sync),
    command: &SetProtectedRefCommand<'_>,
    repository_id: Uuid,
    required_approvals: Option<i16>,
) -> Result<Option<Option<ProtectedRefPolicy>>, SetProtectedRefError> {
    let row = database
        .query_opt(
            "SELECT repository_id, ref_name, required_approvals \
             FROM protected_ref_updates WHERE actor_id = $1 AND idempotency_key = $2",
            &[&command.actor_id, &command.idempotency_key],
        )
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let stored_ref_name: String = row.try_get(1)?;
    let stored_approvals: Option<i16> = row.try_get(2)?;
    if row.try_get::<_, Uuid>(0)? != repository_id
        || stored_ref_name != command.ref_name.as_str()
        || stored_approvals != required_approvals
    {
        return Err(SetProtectedRefError::IdempotencyConflict);
    }
    decode_policy(stored_ref_name, stored_approvals).map(Some)
}

fn decode_policy(
    ref_name: String,
    required_approvals: Option<i16>,
) -> Result<Option<ProtectedRefPolicy>, SetProtectedRefError> {
    let Some(required_approvals) = required_approvals else {
        return Ok(None);
    };
    let ref_name =
        GitRefName::new(ref_name).map_err(|_| SetProtectedRefError::InvalidStoredMetadata)?;
    let required_approvals = u16::try_from(required_approvals)
        .ok()
        .and_then(NonZeroU16::new)
        .ok_or(SetProtectedRefError::InvalidStoredMetadata)?;
    ProtectedRefPolicy::new(ref_name, required_approvals)
        .map(Some)
        .map_err(|_| SetProtectedRefError::InvalidStoredMetadata)
}
