//! Landing contracts for dependency-ordered change stacks.

use std::{error::Error, num::NonZeroU64};

use forge_core::{ActorHandle, CollaborationContent, GitRefName, RepositoryName};
use forge_postgres::{
    CreateChangeCommand, LandChangeCommand, LandChangeError, SetChangeDependenciesCommand,
    create_change, find_change, find_change_landing, land_change, migrate, set_change_dependencies,
};
use uuid::Uuid;

use crate::{
    changes::{ACTOR_ID, MOVED_HEAD_COMMIT_ID, publish, seed_repository},
    support::TestDatabase,
};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

struct StackFixture {
    owner: ActorHandle,
    repository: RepositoryName,
    first: forge_postgres::ChangeRecord,
    second: forge_postgres::ChangeRecord,
}

#[test]
fn dependencies_land_in_order_and_refresh_the_dependent_base() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(stack_landing_contract())
}

async fn stack_landing_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(&mut database).await?;
    let stack = create_stack(&mut database).await?;
    let owner = &stack.owner;
    let repository = &stack.repository;
    let first = &stack.first;
    let second = &stack.second;
    let dependencies = [positive(first.number())?];
    set_change_dependencies(
        database.client_mut()?,
        &SetChangeDependenciesCommand {
            grant_actor_id: ACTOR_ID,
            actor_id: ACTOR_ID,
            idempotency_key: Uuid::new_v4(),
            owner,
            repository,
            number: positive(second.number())?,
            dependency_numbers: &dependencies,
        },
    )
    .await?;
    let blocked = landing(owner, repository, second)?;
    assert!(matches!(
        find_change_landing(database.client()?, &blocked).await,
        Err(LandChangeError::DependenciesNotLanded)
    ));
    assert!(matches!(
        land_change(database.client_mut()?, &blocked).await,
        Err(LandChangeError::DependenciesNotLanded)
    ));

    land_change(database.client_mut()?, &landing(owner, repository, first)?).await?;
    let landed_first = find_change(
        database.client()?,
        ACTOR_ID,
        owner,
        repository,
        positive(first.number())?,
    )
    .await?;
    assert_eq!(landed_first.revision().number(), 1);
    let refreshed = find_change(
        database.client()?,
        ACTOR_ID,
        owner,
        repository,
        positive(second.number())?,
    )
    .await?;
    assert_eq!(refreshed.revision().number(), 2);
    assert_eq!(
        refreshed.revision().base_commit_id(),
        first.revision().head_commit_id()
    );
    land_change(
        database.client_mut()?,
        &landing(owner, repository, &refreshed)?,
    )
    .await?;
    database.close().await
}

async fn create_stack(database: &mut TestDatabase) -> TestResult<StackFixture> {
    publish(
        database,
        3,
        "refs/heads/feature/second",
        None,
        MOVED_HEAD_COMMIT_ID,
    )
    .await?;
    let owner = ActorHandle::new("alice".to_owned())?;
    let repository = RepositoryName::new("project".to_owned())?;
    let content = CollaborationContent::change("Stacked change".to_owned(), String::new())?;
    let first = create(
        database,
        &owner,
        &repository,
        &content,
        "refs/heads/feature/change",
    )
    .await?;
    let second = create(
        database,
        &owner,
        &repository,
        &content,
        "refs/heads/feature/second",
    )
    .await?;
    Ok(StackFixture {
        owner,
        repository,
        first,
        second,
    })
}

async fn create(
    database: &mut TestDatabase,
    owner: &ActorHandle,
    repository: &RepositoryName,
    content: &CollaborationContent,
    head: &str,
) -> TestResult<forge_postgres::ChangeRecord> {
    let head = GitRefName::new(head.to_owned())?;
    Ok(create_change(
        database.client_mut()?,
        &CreateChangeCommand {
            grant_actor_id: ACTOR_ID,
            actor_id: ACTOR_ID,
            idempotency_key: Uuid::new_v4(),
            owner,
            repository,
            content,
            base_ref_name: None,
            head_ref_name: &head,
            issue_links: &[],
        },
    )
    .await?)
}

fn landing<'a>(
    owner: &'a ActorHandle,
    repository: &'a RepositoryName,
    change: &forge_postgres::ChangeRecord,
) -> TestResult<LandChangeCommand<'a>> {
    Ok(LandChangeCommand {
        prepared_merge: None,
        grant_actor_id: ACTOR_ID,
        actor_id: ACTOR_ID,
        idempotency_key: Uuid::new_v4(),
        owner,
        repository,
        number: positive(change.number())?,
        expected_revision_number: positive(change.revision().number())?,
        slices: &[],
    })
}

fn positive(value: u64) -> TestResult<NonZeroU64> {
    NonZeroU64::new(value).ok_or_else(|| "change number must be positive".into())
}
