use std::{collections::HashMap, num::NonZeroU64};

use forge_core::{ActorHandle, ChangeSlice, MAX_CHANGE_SLICES, RepositoryName};
use tokio_postgres::{Client, GenericClient, Transaction};
use uuid::Uuid;

use crate::audit_history::{
    AcceptedRepositoryAudit, RejectedRepositoryAudit, record_accepted_audit_event,
    record_rejected_audit_event,
};

/// Inputs for one idempotent replacement of a parent's review slices.
pub struct SetChangeSlicesCommand<'a> {
    /// Authenticated actor updating the parent change.
    pub actor_id: Uuid,
    /// Actor holding the validated repository grant.
    pub grant_actor_id: Uuid,
    /// Caller-generated identity retained across transport retries.
    pub idempotency_key: Uuid,
    /// Canonical repository owner.
    pub owner: &'a ActorHandle,
    /// Repository name within the owner.
    pub repository: &'a RepositoryName,
    /// Repository-local parent change number.
    pub parent_number: NonZeroU64,
    /// Complete desired review-slice set.
    pub slices: &'a [ChangeSlice],
}

/// Durable result of one review-slice replacement.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChangeSlicesRecord {
    parent_number: NonZeroU64,
    slices: Vec<ChangeSlice>,
}

impl ChangeSlicesRecord {
    /// Returns the updated parent change number.
    #[must_use]
    pub const fn parent_number(&self) -> NonZeroU64 {
        self.parent_number
    }

    /// Returns review slices ordered by repository-local number.
    #[must_use]
    pub fn slices(&self) -> &[ChangeSlice] {
        &self.slices
    }
}

/// Failure to replace one parent's review slices.
#[derive(Debug, thiserror::Error)]
pub enum SetChangeSlicesError {
    /// The actor lacks repository write permission.
    #[error("repository write access is required")]
    PermissionDenied,
    /// The parent change does not exist in the repository.
    #[error("parent change not found")]
    NotFound,
    /// The idempotency key was reused with different input.
    #[error("idempotency key was already used with different input")]
    IdempotencyConflict,
    /// The parent change is no longer open.
    #[error("only an open change can update review slices")]
    ParentNotOpen,
    /// A review slice does not identify a change in the repository.
    #[error("one or more review-slice changes were not found")]
    SliceNotFound,
    /// A review slice is no longer open.
    #[error("only open changes can become review slices")]
    SliceNotOpen,
    /// A review slice number appeared more than once.
    #[error("a review slice can be declared only once")]
    DuplicateSlice,
    /// The parent was included in its own review-slice set.
    #[error("a change cannot be its own review slice")]
    SelfSlice,
    /// A review slice already belongs to another parent.
    #[error("a review slice can belong to only one parent")]
    AlreadyAssigned,
    /// The requested relationship would nest review slices.
    #[error("review slices cannot be nested")]
    NestedSlice,
    /// The command exceeded the review-slice bound.
    #[error("change has too many review slices")]
    TooManySlices,
    /// A number exceeded the `PostgreSQL` range.
    #[error("change number exceeds the supported range")]
    InvalidNumber,
    /// Stored metadata violates domain invariants.
    #[error("stored review-slice metadata is invalid")]
    InvalidStoredMetadata,
    /// `PostgreSQL` rejected the operation.
    #[error(transparent)]
    Database(#[from] tokio_postgres::Error),
}

/// Replaces one open parent's complete review-slice set.
///
/// # Errors
///
/// Returns an error when authorization or input validation fails, a slice is
/// missing, closed, assigned elsewhere, or nested, an idempotency key conflicts,
/// stored metadata is invalid, or `PostgreSQL` rejects the transaction.
pub async fn set_change_slices(
    client: &mut Client,
    command: &SetChangeSlicesCommand<'_>,
) -> Result<ChangeSlicesRecord, SetChangeSlicesError> {
    let result = execute_set_change_slices(client, command).await;
    if let Err(error) = &result
        && let Some(reason) = rejection_reason(error)
    {
        record_rejected_audit_event(
            client,
            &RejectedRepositoryAudit {
                actor_id: command.actor_id,
                owner: command.owner,
                repository: command.repository,
                operation: forge_core::RepositoryAuditOperation::SetChangeSlices,
                target: &format!("!{}", command.parent_number),
                reason,
                idempotency_key: Some(command.idempotency_key),
            },
        )
        .await?;
    }
    result
}

async fn execute_set_change_slices(
    client: &mut Client,
    command: &SetChangeSlicesCommand<'_>,
) -> Result<ChangeSlicesRecord, SetChangeSlicesError> {
    let parent_number = database_number(command.parent_number)?;
    let slices = canonical_slices(command.slices)?;
    let slice_numbers = slices
        .iter()
        .map(|slice| database_number(slice.number()))
        .collect::<Result<Vec<_>, _>>()?;
    let slice_kinds = slices
        .iter()
        .map(|slice| slice.kind().as_str())
        .collect::<Vec<_>>();
    let transaction = client.transaction().await?;
    let repository_id = crate::repository_access::lock_writable_repository(
        &transaction,
        command.grant_actor_id,
        command.owner,
        command.repository,
    )
    .await?
    .ok_or(SetChangeSlicesError::PermissionDenied)?;
    crate::idempotency::lock_actor_key(&transaction, command.actor_id, command.idempotency_key)
        .await?;
    if let Some(record) = replay_update(
        &transaction,
        command,
        repository_id,
        parent_number,
        &slice_numbers,
        &slice_kinds,
    )
    .await?
    {
        audit_accepted(&transaction, repository_id, command).await?;
        transaction.commit().await?;
        return Ok(record);
    }
    let parent_id = open_parent(&transaction, repository_id, parent_number).await?;
    let slice_ids = validate_slices(&transaction, repository_id, parent_id, &slice_numbers).await?;
    transaction
        .execute(
            "DELETE FROM change_slices WHERE parent_change_id = $1",
            &[&parent_id],
        )
        .await?;
    for ((slice_id, slice), kind) in slice_ids.iter().zip(&slices).zip(&slice_kinds) {
        transaction
            .execute(
                "INSERT INTO change_slices \
                 (repository_id, parent_change_id, slice_change_id, kind) \
                 VALUES ($1, $2, $3, $4)",
                &[&repository_id, &parent_id, slice_id, kind],
            )
            .await?;
        debug_assert_eq!(slice.kind().as_str(), *kind);
    }
    transaction
        .execute(
            "INSERT INTO change_slice_updates \
             (actor_id, idempotency_key, repository_id, parent_change_id, \
              parent_change_number, slice_numbers, slice_kinds) \
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
            &[
                &command.actor_id,
                &command.idempotency_key,
                &repository_id,
                &parent_id,
                &parent_number,
                &slice_numbers,
                &slice_kinds,
            ],
        )
        .await?;
    audit_accepted(&transaction, repository_id, command).await?;
    transaction.commit().await?;
    record(parent_number, slices)
}

const fn rejection_reason(error: &SetChangeSlicesError) -> Option<&'static str> {
    match error {
        SetChangeSlicesError::PermissionDenied => Some("permission_denied"),
        SetChangeSlicesError::NotFound => Some("not_found"),
        SetChangeSlicesError::IdempotencyConflict => Some("idempotency_conflict"),
        SetChangeSlicesError::ParentNotOpen => Some("parent_not_open"),
        SetChangeSlicesError::SliceNotFound => Some("slice_not_found"),
        SetChangeSlicesError::SliceNotOpen => Some("slice_not_open"),
        SetChangeSlicesError::DuplicateSlice => Some("duplicate_slice"),
        SetChangeSlicesError::SelfSlice => Some("self_slice"),
        SetChangeSlicesError::AlreadyAssigned => Some("already_assigned"),
        SetChangeSlicesError::NestedSlice => Some("nested_slice"),
        SetChangeSlicesError::TooManySlices => Some("too_many_slices"),
        SetChangeSlicesError::InvalidNumber => Some("invalid_number"),
        SetChangeSlicesError::InvalidStoredMetadata | SetChangeSlicesError::Database(_) => None,
    }
}

async fn audit_accepted(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    command: &SetChangeSlicesCommand<'_>,
) -> Result<(), tokio_postgres::Error> {
    record_accepted_audit_event(
        transaction,
        &AcceptedRepositoryAudit {
            repository_id,
            actor_id: command.actor_id,
            operation: forge_core::RepositoryAuditOperation::SetChangeSlices,
            target: &format!("!{}", command.parent_number),
            idempotency_key: Some(command.idempotency_key),
        },
    )
    .await
}

fn canonical_slices(slices: &[ChangeSlice]) -> Result<Vec<ChangeSlice>, SetChangeSlicesError> {
    if slices.len() > MAX_CHANGE_SLICES {
        return Err(SetChangeSlicesError::TooManySlices);
    }
    let mut slices = slices.to_vec();
    slices.sort_unstable_by_key(|slice| slice.number());
    if slices
        .windows(2)
        .any(|pair| pair[0].number() == pair[1].number())
    {
        return Err(SetChangeSlicesError::DuplicateSlice);
    }
    Ok(slices)
}

async fn open_parent(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    number: i64,
) -> Result<Uuid, SetChangeSlicesError> {
    let row = transaction
        .query_opt(
            "SELECT change.id, change.state, EXISTS( \
               SELECT 1 FROM change_slices WHERE slice_change_id = change.id \
             ) FROM changes AS change \
             WHERE change.repository_id = $1 AND change.number = $2 FOR UPDATE",
            &[&repository_id, &number],
        )
        .await?
        .ok_or(SetChangeSlicesError::NotFound)?;
    if row.try_get::<_, &str>(1)? != "open" {
        return Err(SetChangeSlicesError::ParentNotOpen);
    }
    if row.try_get(2)? {
        return Err(SetChangeSlicesError::NestedSlice);
    }
    Ok(row.try_get(0)?)
}

async fn validate_slices(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    parent_id: Uuid,
    numbers: &[i64],
) -> Result<Vec<Uuid>, SetChangeSlicesError> {
    let rows = transaction
        .query(
            "SELECT change.id, change.number, change.state, parent.parent_change_id, \
               EXISTS(SELECT 1 FROM change_slices AS child \
                      WHERE child.parent_change_id = change.id) \
             FROM changes AS change \
             LEFT JOIN change_slices AS parent ON parent.slice_change_id = change.id \
             WHERE change.repository_id = $1 AND change.number = ANY($2)",
            &[&repository_id, &numbers],
        )
        .await?;
    let by_number = rows
        .into_iter()
        .map(|row| {
            Ok((
                row.try_get::<_, i64>(1)?,
                (
                    row.try_get::<_, Uuid>(0)?,
                    row.try_get::<_, String>(2)?,
                    row.try_get::<_, Option<Uuid>>(3)?,
                    row.try_get::<_, bool>(4)?,
                ),
            ))
        })
        .collect::<Result<HashMap<_, _>, tokio_postgres::Error>>()?;
    numbers
        .iter()
        .map(|number| {
            let (slice_id, state, existing_parent, has_children) = by_number
                .get(number)
                .ok_or(SetChangeSlicesError::SliceNotFound)?;
            if *slice_id == parent_id {
                return Err(SetChangeSlicesError::SelfSlice);
            }
            if state != "open" {
                return Err(SetChangeSlicesError::SliceNotOpen);
            }
            if *has_children {
                return Err(SetChangeSlicesError::NestedSlice);
            }
            if existing_parent.is_some_and(|existing| existing != parent_id) {
                return Err(SetChangeSlicesError::AlreadyAssigned);
            }
            Ok(*slice_id)
        })
        .collect()
}

async fn replay_update(
    database: &(impl GenericClient + Sync),
    command: &SetChangeSlicesCommand<'_>,
    repository_id: Uuid,
    parent_number: i64,
    slice_numbers: &[i64],
    slice_kinds: &[&str],
) -> Result<Option<ChangeSlicesRecord>, SetChangeSlicesError> {
    let row = database
        .query_opt(
            "SELECT repository_id, parent_change_number, slice_numbers, slice_kinds \
             FROM change_slice_updates WHERE actor_id = $1 AND idempotency_key = $2",
            &[&command.actor_id, &command.idempotency_key],
        )
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let stored_numbers: Vec<i64> = row.try_get(2)?;
    let stored_kinds: Vec<String> = row.try_get(3)?;
    if row.try_get::<_, Uuid>(0)? != repository_id
        || row.try_get::<_, i64>(1)? != parent_number
        || stored_numbers != slice_numbers
        || stored_kinds
            .iter()
            .map(String::as_str)
            .ne(slice_kinds.iter().copied())
    {
        return Err(SetChangeSlicesError::IdempotencyConflict);
    }
    decode_record(parent_number, stored_numbers, stored_kinds).map(Some)
}

fn decode_record(
    parent_number: i64,
    slice_numbers: Vec<i64>,
    slice_kinds: Vec<String>,
) -> Result<ChangeSlicesRecord, SetChangeSlicesError> {
    let slices = slice_numbers
        .into_iter()
        .zip(slice_kinds)
        .map(|(number, kind)| {
            Ok::<_, SetChangeSlicesError>(ChangeSlice::new(
                positive_number(number)?,
                forge_core::ChangeSliceKind::try_from(kind.as_str())
                    .map_err(|_| SetChangeSlicesError::InvalidStoredMetadata)?,
            ))
        })
        .collect::<Result<_, _>>()?;
    record(parent_number, slices)
}

fn record(
    parent_number: i64,
    slices: Vec<ChangeSlice>,
) -> Result<ChangeSlicesRecord, SetChangeSlicesError> {
    Ok(ChangeSlicesRecord {
        parent_number: positive_number(parent_number)?,
        slices,
    })
}

fn database_number(number: NonZeroU64) -> Result<i64, SetChangeSlicesError> {
    i64::try_from(number.get()).map_err(|_| SetChangeSlicesError::InvalidNumber)
}

fn positive_number(value: i64) -> Result<NonZeroU64, SetChangeSlicesError> {
    u64::try_from(value)
        .ok()
        .and_then(NonZeroU64::new)
        .ok_or(SetChangeSlicesError::InvalidStoredMetadata)
}
