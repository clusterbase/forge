use std::{collections::HashMap, num::NonZeroU64};

use forge_core::{
    ActorHandle, MAX_CHANGE_DEPENDENCIES, MAX_CHANGE_DEPENDENCY_GRAPH, RepositoryName,
};
use tokio_postgres::{Client, GenericClient, Transaction};
use uuid::Uuid;

use crate::audit_history::{
    AcceptedRepositoryAudit, RejectedRepositoryAudit, record_accepted_audit_event,
    record_rejected_audit_event,
};

/// Inputs for one idempotent replacement of a change's ordered dependencies.
pub struct SetChangeDependenciesCommand<'a> {
    /// Authenticated actor updating the change.
    pub actor_id: Uuid,
    /// Actor holding the validated repository grant.
    pub grant_actor_id: Uuid,
    /// Caller-generated identity retained across transport retries.
    pub idempotency_key: Uuid,
    /// Canonical repository owner.
    pub owner: &'a ActorHandle,
    /// Repository name within the owner.
    pub repository: &'a RepositoryName,
    /// Repository-local change number.
    pub number: NonZeroU64,
    /// Ordered repository-local dependency numbers.
    pub dependency_numbers: &'a [NonZeroU64],
}

/// Durable result of one dependency update.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChangeDependenciesRecord {
    number: NonZeroU64,
    dependency_numbers: Vec<NonZeroU64>,
}

impl ChangeDependenciesRecord {
    /// Returns the updated change number.
    #[must_use]
    pub const fn number(&self) -> NonZeroU64 {
        self.number
    }

    /// Returns dependency numbers in declared order.
    #[must_use]
    pub fn dependency_numbers(&self) -> &[NonZeroU64] {
        &self.dependency_numbers
    }
}

/// Failure to replace one change's dependency list.
#[derive(Debug, thiserror::Error)]
pub enum SetChangeDependenciesError {
    /// The actor lacks repository write permission.
    #[error("repository write access is required")]
    PermissionDenied,
    /// The requested change does not exist in the repository.
    #[error("change not found")]
    NotFound,
    /// The idempotency key was reused with different input.
    #[error("idempotency key was already used with different input")]
    IdempotencyConflict,
    /// The change is no longer open.
    #[error("only an open change can update dependencies")]
    NotOpen,
    /// One dependency does not identify a change in the repository.
    #[error("one or more dependency changes were not found")]
    DependencyNotFound,
    /// One dependency number appeared more than once.
    #[error("a dependency can be declared only once")]
    DuplicateDependency,
    /// The command exceeded the dependency bound.
    #[error("change has too many dependencies")]
    TooManyDependencies,
    /// The requested edges would create a dependency cycle.
    #[error("change dependencies must remain acyclic")]
    Cycle,
    /// The requested dependency closure exceeded its validation bound.
    #[error("change dependency graph is too large")]
    DependencyGraphTooLarge,
    /// A number exceeded the `PostgreSQL` range.
    #[error("change number exceeds the supported range")]
    InvalidNumber,
    /// Stored metadata violates domain invariants.
    #[error("stored change dependency metadata is invalid")]
    InvalidStoredMetadata,
    /// `PostgreSQL` rejected the operation.
    #[error(transparent)]
    Database(#[from] tokio_postgres::Error),
}

/// Replaces one change's ordered dependencies.
///
/// # Errors
///
/// Returns an error when authorization or input validation fails, the update
/// conflicts with prior state, a dependency cycle would result, stored data is
/// invalid, or `PostgreSQL` rejects the transaction.
pub async fn set_change_dependencies(
    client: &mut Client,
    command: &SetChangeDependenciesCommand<'_>,
) -> Result<ChangeDependenciesRecord, SetChangeDependenciesError> {
    let result = execute_set_change_dependencies(client, command).await;
    if let Err(error) = &result
        && let Some(reason) = rejection_reason(error)
    {
        record_rejected_audit_event(
            client,
            &RejectedRepositoryAudit {
                actor_id: command.actor_id,
                owner: command.owner,
                repository: command.repository,
                operation: forge_core::RepositoryAuditOperation::SetChangeDependencies,
                target: &format!("!{}", command.number),
                reason,
                idempotency_key: Some(command.idempotency_key),
            },
        )
        .await?;
    }
    result
}

async fn execute_set_change_dependencies(
    client: &mut Client,
    command: &SetChangeDependenciesCommand<'_>,
) -> Result<ChangeDependenciesRecord, SetChangeDependenciesError> {
    let number = database_number(command.number)?;
    let dependency_numbers = canonical_dependencies(command.dependency_numbers)?;

    let transaction = client.transaction().await?;
    transaction
        .batch_execute("SET LOCAL statement_timeout = '4s'")
        .await?;
    let repository_id = crate::repository_access::lock_writable_repository(
        &transaction,
        command.grant_actor_id,
        command.owner,
        command.repository,
    )
    .await?
    .ok_or(SetChangeDependenciesError::PermissionDenied)?;
    crate::idempotency::lock_actor_key(&transaction, command.actor_id, command.idempotency_key)
        .await?;
    if let Some(record) = replay_update(
        &transaction,
        command.actor_id,
        command.idempotency_key,
        repository_id,
        number,
        &dependency_numbers,
    )
    .await?
    {
        audit_accepted(&transaction, repository_id, command).await?;
        transaction.commit().await?;
        return Ok(record);
    }

    let change_id = open_change(&transaction, repository_id, number).await?;
    let dependency_ids = dependency_ids(&transaction, repository_id, &dependency_numbers).await?;
    reject_cycle(&transaction, change_id, &dependency_ids).await?;
    transaction
        .execute(
            "DELETE FROM change_dependencies WHERE change_id = $1",
            &[&change_id],
        )
        .await?;
    transaction
        .execute(
            "INSERT INTO change_dependencies \
             (repository_id, change_id, dependency_change_id, position) \
             SELECT $1, $2, dependency.id, (dependency.position - 1)::SMALLINT \
             FROM UNNEST($3::UUID[]) WITH ORDINALITY AS dependency(id, position)",
            &[&repository_id, &change_id, &dependency_ids],
        )
        .await?;
    transaction
        .execute(
            "INSERT INTO change_dependency_updates \
             (actor_id, idempotency_key, repository_id, change_id, change_number, \
              dependency_numbers) VALUES ($1, $2, $3, $4, $5, $6)",
            &[
                &command.actor_id,
                &command.idempotency_key,
                &repository_id,
                &change_id,
                &number,
                &dependency_numbers,
            ],
        )
        .await?;
    audit_accepted(&transaction, repository_id, command).await?;
    transaction.commit().await?;
    record(number, dependency_numbers)
}

fn canonical_dependencies(numbers: &[NonZeroU64]) -> Result<Vec<i64>, SetChangeDependenciesError> {
    if numbers.len() > MAX_CHANGE_DEPENDENCIES {
        return Err(SetChangeDependenciesError::TooManyDependencies);
    }
    let dependency_numbers = numbers
        .iter()
        .copied()
        .map(database_number)
        .collect::<Result<Vec<_>, _>>()?;
    let mut unique = dependency_numbers.clone();
    unique.sort_unstable();
    unique.dedup();
    if unique.len() != dependency_numbers.len() {
        return Err(SetChangeDependenciesError::DuplicateDependency);
    }

    Ok(dependency_numbers)
}

const fn rejection_reason(error: &SetChangeDependenciesError) -> Option<&'static str> {
    match error {
        SetChangeDependenciesError::PermissionDenied => Some("permission_denied"),
        SetChangeDependenciesError::NotFound => Some("not_found"),
        SetChangeDependenciesError::IdempotencyConflict => Some("idempotency_conflict"),
        SetChangeDependenciesError::NotOpen => Some("not_open"),
        SetChangeDependenciesError::DependencyNotFound => Some("dependency_not_found"),
        SetChangeDependenciesError::DuplicateDependency => Some("duplicate_dependency"),
        SetChangeDependenciesError::TooManyDependencies => Some("too_many_dependencies"),
        SetChangeDependenciesError::Cycle => Some("cycle"),
        SetChangeDependenciesError::DependencyGraphTooLarge => Some("dependency_graph_too_large"),
        SetChangeDependenciesError::InvalidNumber => Some("invalid_number"),
        SetChangeDependenciesError::InvalidStoredMetadata
        | SetChangeDependenciesError::Database(_) => None,
    }
}

async fn audit_accepted(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    command: &SetChangeDependenciesCommand<'_>,
) -> Result<(), tokio_postgres::Error> {
    record_accepted_audit_event(
        transaction,
        &AcceptedRepositoryAudit {
            repository_id,
            actor_id: command.actor_id,
            operation: forge_core::RepositoryAuditOperation::SetChangeDependencies,
            target: &format!("!{}", command.number),
            idempotency_key: Some(command.idempotency_key),
        },
    )
    .await
}

async fn replay_update(
    database: &(impl GenericClient + Sync),
    actor_id: Uuid,
    idempotency_key: Uuid,
    repository_id: Uuid,
    number: i64,
    dependency_numbers: &[i64],
) -> Result<Option<ChangeDependenciesRecord>, SetChangeDependenciesError> {
    let row = database
        .query_opt(
            "SELECT repository_id, change_number, dependency_numbers \
             FROM change_dependency_updates \
             WHERE actor_id = $1 AND idempotency_key = $2",
            &[&actor_id, &idempotency_key],
        )
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let stored_numbers: Vec<i64> = row.try_get(2)?;
    if row.try_get::<_, Uuid>(0)? != repository_id
        || row.try_get::<_, i64>(1)? != number
        || stored_numbers != dependency_numbers
    {
        return Err(SetChangeDependenciesError::IdempotencyConflict);
    }
    record(number, stored_numbers).map(Some)
}

async fn open_change(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    number: i64,
) -> Result<Uuid, SetChangeDependenciesError> {
    let row = transaction
        .query_opt(
            "SELECT id, state FROM changes \
             WHERE repository_id = $1 AND number = $2 FOR UPDATE",
            &[&repository_id, &number],
        )
        .await?
        .ok_or(SetChangeDependenciesError::NotFound)?;
    if row.try_get::<_, &str>(1)? != "open" {
        return Err(SetChangeDependenciesError::NotOpen);
    }
    Ok(row.try_get(0)?)
}

async fn dependency_ids(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    numbers: &[i64],
) -> Result<Vec<Uuid>, SetChangeDependenciesError> {
    let rows = transaction
        .query(
            "SELECT id, number FROM changes \
             WHERE repository_id = $1 AND number = ANY($2)",
            &[&repository_id, &numbers],
        )
        .await?;
    let by_number = rows
        .into_iter()
        .map(|row| Ok((row.try_get::<_, i64>(1)?, row.try_get::<_, Uuid>(0)?)))
        .collect::<Result<HashMap<_, _>, tokio_postgres::Error>>()?;
    numbers
        .iter()
        .map(|number| {
            by_number
                .get(number)
                .copied()
                .ok_or(SetChangeDependenciesError::DependencyNotFound)
        })
        .collect()
}

async fn reject_cycle(
    transaction: &Transaction<'_>,
    change_id: Uuid,
    dependency_ids: &[Uuid],
) -> Result<(), SetChangeDependenciesError> {
    let visit_limit = i64::try_from(MAX_CHANGE_DEPENDENCY_GRAPH + 1)
        .map_err(|_| SetChangeDependenciesError::DependencyGraphTooLarge)?;
    let row = transaction
        .query_one(
            "WITH RECURSIVE reachable(id) AS ( \
               SELECT unnest($2::UUID[]) \
               UNION \
               SELECT edge.dependency_change_id FROM change_dependencies AS edge \
               JOIN reachable ON edge.change_id = reachable.id \
             ), bounded AS ( \
               SELECT id FROM reachable LIMIT $3 \
             ) \
             SELECT COALESCE(BOOL_OR(id = $1), FALSE), COUNT(*) = $3 FROM bounded",
            &[&change_id, &dependency_ids, &visit_limit],
        )
        .await?;
    let cycle: bool = row.try_get(0)?;
    let too_large: bool = row.try_get(1)?;
    if cycle {
        return Err(SetChangeDependenciesError::Cycle);
    }
    if too_large {
        return Err(SetChangeDependenciesError::DependencyGraphTooLarge);
    }
    Ok(())
}

fn database_number(number: NonZeroU64) -> Result<i64, SetChangeDependenciesError> {
    i64::try_from(number.get()).map_err(|_| SetChangeDependenciesError::InvalidNumber)
}

fn record(
    number: i64,
    dependency_numbers: Vec<i64>,
) -> Result<ChangeDependenciesRecord, SetChangeDependenciesError> {
    let number = positive_number(number)?;
    let dependency_numbers = dependency_numbers
        .into_iter()
        .map(positive_number)
        .collect::<Result<_, _>>()?;
    Ok(ChangeDependenciesRecord {
        number,
        dependency_numbers,
    })
}

fn positive_number(value: i64) -> Result<NonZeroU64, SetChangeDependenciesError> {
    u64::try_from(value)
        .ok()
        .and_then(NonZeroU64::new)
        .ok_or(SetChangeDependenciesError::InvalidStoredMetadata)
}
