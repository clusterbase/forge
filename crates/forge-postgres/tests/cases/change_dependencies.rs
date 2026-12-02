//! Repository change-stack persistence contracts.

use std::{error::Error, num::NonZeroU64};

use forge_core::{ActorHandle, MAX_CHANGE_DEPENDENCY_GRAPH, RepositoryName};
use forge_postgres::{
    SetChangeDependenciesCommand, SetChangeDependenciesError, migrate, set_change_dependencies,
};
use uuid::Uuid;

use crate::support::{TestDatabase, assert_accepted_audit_event, assert_rejected_audit_event};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

const ACTOR_ID: Uuid = Uuid::from_u128(0x4000_0000_0000_0000_0000_0000_0000_0391);
const READER_ID: Uuid = Uuid::from_u128(0x4000_0000_0000_0000_0000_0000_0000_0392);
const REPOSITORY_ID: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0391);

#[test]
fn dependency_updates_preserve_declared_order() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(dependency_order_contract())
}

async fn dependency_order_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_changes(&database).await?;
    let owner = ActorHandle::new("alice".to_owned())?;
    let repository = RepositoryName::new("project".to_owned())?;
    let dependencies = [positive(2)?, positive(1)?];
    let idempotency_key = Uuid::new_v4();
    let result = set_change_dependencies(
        database.client_mut()?,
        &SetChangeDependenciesCommand {
            grant_actor_id: ACTOR_ID,
            actor_id: ACTOR_ID,
            idempotency_key,
            owner: &owner,
            repository: &repository,
            number: positive(3)?,
            dependency_numbers: &dependencies,
        },
    )
    .await?;
    assert_accepted_audit_event(database.client()?, "change.dependencies.set").await?;
    assert_eq!(result.dependency_numbers(), dependencies);
    let replayed = set_change_dependencies(
        database.client_mut()?,
        &SetChangeDependenciesCommand {
            grant_actor_id: ACTOR_ID,
            actor_id: ACTOR_ID,
            idempotency_key,
            owner: &owner,
            repository: &repository,
            number: positive(3)?,
            dependency_numbers: &dependencies,
        },
    )
    .await?;
    assert_eq!(replayed, result);
    let reversed = [positive(1)?, positive(2)?];
    assert!(matches!(
        set_change_dependencies(
            database.client_mut()?,
            &SetChangeDependenciesCommand {
                grant_actor_id: ACTOR_ID,
                actor_id: ACTOR_ID,
                idempotency_key,
                owner: &owner,
                repository: &repository,
                number: positive(3)?,
                dependency_numbers: &reversed,
            },
        )
        .await,
        Err(SetChangeDependenciesError::IdempotencyConflict)
    ));
    assert_rejected_audit_event(
        database.client()?,
        "change.dependencies.set",
        "idempotency_conflict",
    )
    .await?;
    let stored: Vec<i64> = database
        .client()?
        .query(
            "SELECT dependency.number FROM change_dependencies AS edge \
             JOIN changes AS dependency ON dependency.id = edge.dependency_change_id \
             JOIN changes AS change ON change.id = edge.change_id \
             WHERE change.number = 3 ORDER BY edge.position",
            &[],
        )
        .await?
        .iter()
        .map(|row| row.try_get(0))
        .collect::<Result<_, _>>()?;
    assert_eq!(stored, [2, 1]);
    database.close().await
}

#[test]
fn dependency_updates_reject_cycles_without_replacing_prior_edges() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(dependency_cycle_contract())
}

#[test]
fn dependency_updates_require_repository_write_access() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(dependency_authorization_contract())
}

#[test]
fn dependency_updates_reject_an_excessive_transitive_graph() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(dependency_graph_bound_contract())
}

#[test]
fn dependency_updates_replace_the_maximum_direct_dependencies() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(maximum_dependency_count_contract())
}

async fn maximum_dependency_count_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_changes(&database).await?;
    database
        .client()?
        .execute(
            "INSERT INTO changes \
             (id, repository_id, number, author_actor_id, idempotency_key, title, body, \
              head_ref_name) \
             SELECT md5('direct-' || number::TEXT)::UUID, $1, number, $2, \
               md5('direct-key-' || number::TEXT)::UUID, 'Direct dependency', '', \
               'refs/heads/direct-' || number::TEXT \
             FROM generate_series(4::BIGINT, 101) AS number",
            &[&REPOSITORY_ID, &ACTOR_ID],
        )
        .await?;
    let owner = ActorHandle::new("alice".to_owned())?;
    let repository = RepositoryName::new("project".to_owned())?;
    let dependencies = (2..=101).map(positive).collect::<TestResult<Vec<_>>>()?;
    let result = set_change_dependencies(
        database.client_mut()?,
        &command(&owner, &repository, 1, &dependencies)?,
    )
    .await?;
    assert_eq!(result.dependency_numbers(), dependencies);
    database.close().await
}

async fn dependency_graph_bound_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_changes(&database).await?;
    let last_number = i64::try_from(MAX_CHANGE_DEPENDENCY_GRAPH)? + 4;
    database
        .client()?
        .execute(
            "INSERT INTO changes \
             (id, repository_id, number, author_actor_id, idempotency_key, title, body, \
              head_ref_name) \
             SELECT md5('change-' || number::TEXT)::UUID, $1, number, $2, \
               md5('key-' || number::TEXT)::UUID, 'Graph node', '', \
               'refs/heads/graph-' || number::TEXT \
             FROM generate_series(4::BIGINT, $3) AS number",
            &[&REPOSITORY_ID, &ACTOR_ID, &last_number],
        )
        .await?;
    database
        .client()?
        .execute(
            "INSERT INTO change_dependencies \
             (repository_id, change_id, dependency_change_id, position) \
             SELECT $1, md5('change-' || number::TEXT)::UUID, \
               md5('change-' || (number - 1)::TEXT)::UUID, 0 \
             FROM generate_series(5::BIGINT, $2) AS number",
            &[&REPOSITORY_ID, &last_number],
        )
        .await?;
    let owner = ActorHandle::new("alice".to_owned())?;
    let repository = RepositoryName::new("project".to_owned())?;
    let dependencies = [positive(u64::try_from(last_number)?)?];
    let result = set_change_dependencies(
        database.client_mut()?,
        &command(&owner, &repository, 1, &dependencies)?,
    )
    .await;
    assert!(matches!(
        result,
        Err(SetChangeDependenciesError::DependencyGraphTooLarge)
    ));
    database.close().await
}

async fn dependency_authorization_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_changes(&database).await?;
    let owner = ActorHandle::new("alice".to_owned())?;
    let repository = RepositoryName::new("project".to_owned())?;
    let dependencies = [positive(1)?];
    let mut command = command(&owner, &repository, 2, &dependencies)?;
    command.actor_id = READER_ID;
    command.grant_actor_id = READER_ID;
    assert!(matches!(
        set_change_dependencies(database.client_mut()?, &command).await,
        Err(SetChangeDependenciesError::PermissionDenied)
    ));
    database.close().await
}

async fn dependency_cycle_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_changes(&database).await?;
    let owner = ActorHandle::new("alice".to_owned())?;
    let repository = RepositoryName::new("project".to_owned())?;
    let first = [positive(1)?];
    set_change_dependencies(
        database.client_mut()?,
        &command(&owner, &repository, 2, &first)?,
    )
    .await?;
    let second = [positive(2)?];
    assert!(matches!(
        set_change_dependencies(
            database.client_mut()?,
            &command(&owner, &repository, 1, &second)?,
        )
        .await,
        Err(SetChangeDependenciesError::Cycle)
    ));
    let edge_count: i64 = database
        .client()?
        .query_one("SELECT COUNT(*) FROM change_dependencies", &[])
        .await?
        .try_get(0)?;
    assert_eq!(edge_count, 1);
    database.close().await
}

fn command<'a>(
    owner: &'a ActorHandle,
    repository: &'a RepositoryName,
    number: u64,
    dependency_numbers: &'a [NonZeroU64],
) -> TestResult<SetChangeDependenciesCommand<'a>> {
    Ok(SetChangeDependenciesCommand {
        grant_actor_id: ACTOR_ID,
        actor_id: ACTOR_ID,
        idempotency_key: Uuid::new_v4(),
        owner,
        repository,
        number: positive(number)?,
        dependency_numbers,
    })
}

async fn seed_changes(database: &TestDatabase) -> TestResult {
    database
        .client()?
        .execute(
            "INSERT INTO actors (id, kind, handle) VALUES \
             ($1, 'human', 'alice'), ($2, 'human', 'reader')",
            &[&ACTOR_ID, &READER_ID],
        )
        .await?;
    database
        .client()?
        .execute(
            "INSERT INTO repositories (id, object_format, owner_actor_id, name) \
             VALUES ($1, 'sha1', $2, 'project')",
            &[&REPOSITORY_ID, &ACTOR_ID],
        )
        .await?;
    database
        .client()?
        .execute(
            "INSERT INTO repository_permissions (repository_id, actor_id, permission) \
             VALUES ($1, $2, 'write'), ($1, $3, 'read')",
            &[&REPOSITORY_ID, &ACTOR_ID, &READER_ID],
        )
        .await?;
    for number in 1_i64..=3 {
        database
            .client()?
            .execute(
                "INSERT INTO changes \
                 (id, repository_id, number, author_actor_id, idempotency_key, title, body, \
                  head_ref_name) \
                 VALUES ($1, $2, $3, $4, $5, $6, '', $7)",
                &[
                    &Uuid::new_v4(),
                    &REPOSITORY_ID,
                    &number,
                    &ACTOR_ID,
                    &Uuid::new_v4(),
                    &format!("Change {number}"),
                    &format!("refs/heads/change-{number}"),
                ],
            )
            .await?;
    }
    Ok(())
}

fn positive(value: u64) -> TestResult<NonZeroU64> {
    NonZeroU64::new(value).ok_or_else(|| "change number must be positive".into())
}
