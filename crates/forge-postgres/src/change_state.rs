use crate::audit_history::{
    AcceptedRepositoryAudit, RejectedRepositoryAudit, record_accepted_audit_event,
    record_rejected_audit_event,
};
use forge_core::{ActorHandle, ChangeState, RepositoryName};
use std::num::NonZeroU64;
use tokio_postgres::{Client, Transaction};
use uuid::Uuid;

/// Input for an explicit close or reopen operation.
#[derive(Clone, Copy)]
pub struct SetChangeStateCommand<'a> {
    /// Authenticated actor.
    pub actor_id: Uuid,
    /// Actor holding the validated repository grant.
    pub grant_actor_id: Uuid,
    /// Stable command retry identity.
    pub idempotency_key: Uuid,
    /// Canonical repository owner.
    pub owner: &'a ActorHandle,
    /// Canonical repository name.
    pub repository: &'a RepositoryName,
    /// Positive repository-local PR number.
    pub change_number: NonZeroU64,
    /// Requested Open or Closed state.
    pub state: ChangeState,
}

/// Durable receipt; later commands may have changed the current state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChangeStateChangeRecord {
    /// Repository-local PR number.
    pub change_number: u64,
    /// State recorded by this operation.
    pub state: ChangeState,
}

/// Failure to close or reopen a PR.
#[derive(Debug, thiserror::Error)]
pub enum SetChangeStateError {
    /// Missing change or unavailable write access.
    #[error("change not found")]
    NotFound,
    /// Only Open and Closed may be selected.
    #[error("state must be open or closed")]
    InvalidState,
    /// Number exceeds durable bounds.
    #[error("change number exceeds the supported range")]
    InvalidNumber,
    /// Input differs from an earlier use of the key.
    #[error("idempotency key was already used with different input")]
    IdempotencyConflict,
    /// Merged changes are terminal.
    #[error("landed changes cannot be closed or reopened")]
    Landed,
    /// Reopening requires both tracked branches.
    #[error("change source branches are unavailable")]
    MissingRefs,
    /// Stored metadata violates invariants.
    #[error("stored change state metadata is invalid")]
    InvalidStoredMetadata,
    /// Database rejected the operation.
    #[error(transparent)]
    Database(#[from] tokio_postgres::Error),
}

/// Executes an authorized, audited, retryable lifecycle mutation.
///
/// # Errors
///
/// Rejects unavailable write access, conflicting retry input, landed changes
/// and reopen requests whose source branches no longer exist.
pub async fn set_change_state(
    client: &mut Client,
    command: &SetChangeStateCommand<'_>,
) -> Result<ChangeStateChangeRecord, SetChangeStateError> {
    let result = execute_set_change_state(client, command).await;
    if let Err(error) = &result
        && let Some(reason) = set_change_state_rejection_reason(error)
    {
        record_rejected_audit_event(
            client,
            &RejectedRepositoryAudit {
                actor_id: command.actor_id,
                owner: command.owner,
                repository: command.repository,
                operation: change_state_operation(command.state),
                target: &format!("#{}", command.change_number),
                reason,
                idempotency_key: Some(command.idempotency_key),
            },
        )
        .await?;
    }
    result
}

async fn execute_set_change_state(
    client: &mut Client,
    command: &SetChangeStateCommand<'_>,
) -> Result<ChangeStateChangeRecord, SetChangeStateError> {
    let number = i64::try_from(command.change_number.get())
        .map_err(|_| SetChangeStateError::InvalidNumber)?;
    if command.state == ChangeState::Landed {
        return Err(SetChangeStateError::InvalidState);
    }
    let transaction = client.transaction().await?;
    let repository_id = writable_change_repository(&transaction, command).await?;
    crate::idempotency::lock_actor_key(&transaction, command.actor_id, command.idempotency_key)
        .await?;
    let (change_id, previous_state) = locked_change(&transaction, repository_id, number).await?;

    if let Some(existing) = transaction
        .query_opt(
            "SELECT change.repository_id, receipt.change_id, receipt.new_state
             FROM change_state_changes AS receipt
             JOIN changes AS change ON change.id = receipt.change_id
             WHERE receipt.actor_id = $1 AND receipt.idempotency_key = $2",
            &[&command.actor_id, &command.idempotency_key],
        )
        .await?
    {
        let recorded_state = decode_change_state(existing.try_get(2)?)?;
        if existing.try_get::<_, Uuid>(0)? != repository_id
            || existing.try_get::<_, Uuid>(1)? != change_id
            || recorded_state != command.state
        {
            return Err(SetChangeStateError::IdempotencyConflict);
        }
        record_accepted_change_state_audit(&transaction, repository_id, command).await?;
        transaction.commit().await?;
        return Ok(ChangeStateChangeRecord {
            change_number: command.change_number.get(),
            state: recorded_state,
        });
    }

    if previous_state == ChangeState::Landed {
        return Err(SetChangeStateError::Landed);
    }
    if command.state == ChangeState::Open {
        ensure_source_refs(&transaction, change_id, repository_id).await?;
    }
    transaction
        .execute(
            "UPDATE changes SET state = $2, updated_at = CURRENT_TIMESTAMP WHERE id = $1",
            &[&change_id, &command.state.as_str()],
        )
        .await?;
    if command.state == ChangeState::Open {
        crate::change_revisions::refresh_change_revision(&transaction, repository_id, change_id)
            .await?;
    }
    transaction
        .execute(
            "INSERT INTO change_state_changes
             (actor_id, idempotency_key, change_id, previous_state, new_state)
             VALUES ($1, $2, $3, $4, $5)",
            &[
                &command.actor_id,
                &command.idempotency_key,
                &change_id,
                &previous_state.as_str(),
                &command.state.as_str(),
            ],
        )
        .await?;
    record_accepted_change_state_audit(&transaction, repository_id, command).await?;
    transaction.commit().await?;
    Ok(ChangeStateChangeRecord {
        change_number: command.change_number.get(),
        state: command.state,
    })
}

async fn writable_change_repository(
    transaction: &Transaction<'_>,
    command: &SetChangeStateCommand<'_>,
) -> Result<Uuid, SetChangeStateError> {
    transaction
        .query_opt(
            "SELECT repository.id FROM repositories AS repository
             JOIN actor_repository_paths AS owner ON owner.id = repository.owner_actor_id
             JOIN repository_permissions AS permission
               ON permission.repository_id = repository.id AND permission.actor_id = $1
             WHERE owner.handle = $2 AND repository.name = $3
               AND permission.permission = 'write' FOR UPDATE OF repository",
            &[
                &command.grant_actor_id,
                &command.owner.as_str(),
                &command.repository.as_str(),
            ],
        )
        .await?
        .map(|row| row.try_get(0))
        .transpose()?
        .ok_or(SetChangeStateError::NotFound)
}

async fn locked_change(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    number: i64,
) -> Result<(Uuid, ChangeState), SetChangeStateError> {
    let row = transaction
        .query_opt(
            "SELECT id, state FROM changes
             WHERE repository_id = $1 AND number = $2
             FOR UPDATE",
            &[&repository_id, &number],
        )
        .await?
        .ok_or(SetChangeStateError::NotFound)?;
    Ok((row.try_get(0)?, decode_change_state(row.try_get(1)?)?))
}

async fn record_accepted_change_state_audit(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    command: &SetChangeStateCommand<'_>,
) -> Result<(), tokio_postgres::Error> {
    record_accepted_audit_event(
        transaction,
        &AcceptedRepositoryAudit {
            repository_id,
            actor_id: command.actor_id,
            operation: change_state_operation(command.state),
            target: &format!("#{}", command.change_number),
            idempotency_key: Some(command.idempotency_key),
        },
    )
    .await
}

const fn change_state_operation(state: ChangeState) -> forge_core::RepositoryAuditOperation {
    match state {
        ChangeState::Open => forge_core::RepositoryAuditOperation::ReopenChange,
        ChangeState::Closed => forge_core::RepositoryAuditOperation::CloseChange,
        ChangeState::Landed => forge_core::RepositoryAuditOperation::LandChange,
    }
}

const fn set_change_state_rejection_reason(error: &SetChangeStateError) -> Option<&'static str> {
    match error {
        SetChangeStateError::NotFound => Some("not_found"),
        SetChangeStateError::InvalidNumber => Some("invalid_number"),
        SetChangeStateError::Landed => Some("landed"),
        SetChangeStateError::MissingRefs => Some("missing_refs"),
        SetChangeStateError::IdempotencyConflict => Some("idempotency_conflict"),
        SetChangeStateError::InvalidState
        | SetChangeStateError::InvalidStoredMetadata
        | SetChangeStateError::Database(_) => None,
    }
}

fn decode_change_state(value: &str) -> Result<ChangeState, SetChangeStateError> {
    ChangeState::try_from(value).map_err(|_| SetChangeStateError::InvalidStoredMetadata)
}

async fn ensure_source_refs(
    transaction: &Transaction<'_>,
    change_id: Uuid,
    repository_id: Uuid,
) -> Result<(), SetChangeStateError> {
    let row = transaction.query_one(
        "SELECT EXISTS (
            SELECT 1 FROM changes AS change
            JOIN repositories AS repository ON repository.id = change.repository_id
            JOIN repository_refs AS head ON head.repository_id = change.repository_id
                AND head.name = change.head_ref_name
            JOIN repository_refs AS base ON base.repository_id = change.repository_id
                AND base.name = COALESCE(change.requested_base_ref_name, repository.default_ref_name)
            WHERE change.id = $1 AND change.repository_id = $2
        )", &[&change_id, &repository_id],
    ).await?;
    if !row.try_get::<_, bool>(0)? {
        return Err(SetChangeStateError::MissingRefs);
    }
    Ok(())
}
