//! Repository issue persistence contracts.

use std::{
    error::Error,
    num::{NonZeroU32, NonZeroU64},
};

use forge_core::{ActorHandle, CollaborationContent, IssueState, RepositoryName};
use forge_postgres::{
    CreateIssueError, FindIssueError, ListIssuesError, SetIssueStateCommand, SetIssueStateError,
    create_issue, find_issue, list_issues, migrate, set_issue_state,
};
use uuid::Uuid;

use crate::support::{TestDatabase, assert_accepted_audit_event, assert_rejected_audit_event};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

pub(super) const ACTOR_ID: Uuid = Uuid::from_u128(0x4000_0000_0000_0000_0000_0000_0000_0211);
pub(super) const OTHER_ACTOR_ID: Uuid = Uuid::from_u128(0x4000_0000_0000_0000_0000_0000_0000_0212);
pub(super) const REPOSITORY_ID: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0211);
const FIRST_KEY: Uuid = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0211);
const SECOND_KEY: Uuid = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0212);
const CONCURRENT_KEY: Uuid = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0213);
const CLOSE_KEY: Uuid = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0214);
const REOPEN_KEY: Uuid = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0215);
const CONCURRENT_STATE_KEY: Uuid = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0216);

#[test]
fn issue_schema_is_repository_scoped_and_bounded() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(issue_schema_contract())
}

#[test]
fn issue_commands_are_authorized_idempotent_and_repository_numbered() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(issue_command_contract())
}

#[test]
fn issue_state_commands_are_idempotent_authorized_and_filterable() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(issue_state_contract())
}

async fn issue_state_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(database.client()?).await?;
    let owner = ActorHandle::new("alice".to_owned())?;
    let repository = RepositoryName::new("project".to_owned())?;
    create_issue(
        database.client_mut()?,
        ACTOR_ID,
        FIRST_KEY,
        &owner,
        &repository,
        &CollaborationContent::issue("Lifecycle".to_owned(), String::new())?,
    )
    .await?;
    let issue_number = NonZeroU64::new(1).ok_or("issue number must be positive")?;
    prove_close_state_contract(&mut database, &owner, &repository, issue_number).await?;
    prove_state_filters(&database, &owner, &repository).await?;
    prove_reopen(&mut database, &owner, &repository, issue_number).await?;
    prove_concurrent_state_retry(&mut database, &owner, &repository, issue_number).await?;
    database.close().await
}

async fn prove_close_state_contract(
    database: &mut TestDatabase,
    owner: &ActorHandle,
    repository: &RepositoryName,
    issue_number: NonZeroU64,
) -> TestResult {
    let closed = SetIssueStateCommand {
        actor_id: ACTOR_ID,
        idempotency_key: CLOSE_KEY,
        owner,
        repository,
        issue_number,
        state: IssueState::Closed,
    };
    let result = set_issue_state(database.client_mut()?, &closed).await?;
    assert_accepted_audit_event(database.client()?, "issue.close").await?;
    assert_eq!(result.issue_number(), 1);
    assert_eq!(result.state(), IssueState::Closed);
    assert_eq!(
        find_issue(
            database.client()?,
            ACTOR_ID,
            owner,
            repository,
            issue_number
        )
        .await?
        .state(),
        IssueState::Closed
    );
    assert_eq!(
        set_issue_state(database.client_mut()?, &closed).await?,
        result
    );

    let conflicting_reuse = SetIssueStateCommand {
        state: IssueState::Open,
        ..closed
    };
    assert!(matches!(
        set_issue_state(database.client_mut()?, &conflicting_reuse).await,
        Err(SetIssueStateError::IdempotencyConflict)
    ));
    assert_rejected_audit_event(database.client()?, "issue.reopen", "idempotency_conflict").await?;
    let denied = SetIssueStateCommand {
        actor_id: OTHER_ACTOR_ID,
        idempotency_key: Uuid::new_v4(),
        state: IssueState::Open,
        ..closed
    };
    assert!(matches!(
        set_issue_state(database.client_mut()?, &denied).await,
        Err(SetIssueStateError::NotFound)
    ));
    assert_rejected_audit_event(database.client()?, "issue.reopen", "not_found").await?;
    Ok(())
}

async fn prove_state_filters(
    database: &TestDatabase,
    owner: &ActorHandle,
    repository: &RepositoryName,
) -> TestResult {
    let open = list_issues(
        database.client()?,
        ACTOR_ID,
        owner,
        repository,
        NonZeroU32::new(10).ok_or("list limit must be nonzero")?,
        Some(IssueState::Open),
    )
    .await?;
    assert!(open.is_empty());
    let closed_issues = list_issues(
        database.client()?,
        ACTOR_ID,
        owner,
        repository,
        NonZeroU32::new(10).ok_or("list limit must be nonzero")?,
        Some(IssueState::Closed),
    )
    .await?;
    assert_eq!(closed_issues.len(), 1);
    assert_eq!(closed_issues[0].state(), IssueState::Closed);
    let all_issues = list_issues(
        database.client()?,
        ACTOR_ID,
        owner,
        repository,
        NonZeroU32::new(10).ok_or("list limit must be nonzero")?,
        None,
    )
    .await?;
    assert_eq!(all_issues.len(), 1);
    Ok(())
}

async fn prove_reopen(
    database: &mut TestDatabase,
    owner: &ActorHandle,
    repository: &RepositoryName,
    issue_number: NonZeroU64,
) -> TestResult {
    let reopened = set_issue_state(
        database.client_mut()?,
        &SetIssueStateCommand {
            actor_id: ACTOR_ID,
            idempotency_key: REOPEN_KEY,
            owner,
            repository,
            issue_number,
            state: IssueState::Open,
        },
    )
    .await?;
    assert_eq!(reopened.state(), IssueState::Open);
    assert_accepted_audit_event(database.client()?, "issue.reopen").await?;
    Ok(())
}

async fn prove_concurrent_state_retry(
    database: &mut TestDatabase,
    owner: &ActorHandle,
    repository: &RepositoryName,
    issue_number: NonZeroU64,
) -> TestResult {
    let mut first_client = database.additional_client().await?;
    let mut second_client = database.additional_client().await?;
    let first_owner = owner.clone();
    let first_repository = repository.clone();
    let first_attempt = tokio::spawn(async move {
        set_issue_state(
            &mut first_client,
            &SetIssueStateCommand {
                actor_id: ACTOR_ID,
                idempotency_key: CONCURRENT_STATE_KEY,
                owner: &first_owner,
                repository: &first_repository,
                issue_number,
                state: IssueState::Closed,
            },
        )
        .await
    });
    let second_owner = owner.clone();
    let second_repository = repository.clone();
    let second_attempt = tokio::spawn(async move {
        set_issue_state(
            &mut second_client,
            &SetIssueStateCommand {
                actor_id: ACTOR_ID,
                idempotency_key: CONCURRENT_STATE_KEY,
                owner: &second_owner,
                repository: &second_repository,
                issue_number,
                state: IssueState::Closed,
            },
        )
        .await
    });
    assert_eq!(first_attempt.await??, second_attempt.await??);
    Ok(())
}

async fn issue_schema_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;

    let tables = database
        .client()?
        .query(
            "SELECT table_name FROM information_schema.tables \
             WHERE table_schema = 'public' AND table_name = ANY($1) \
             ORDER BY table_name",
            &[&&[
                "issue_comments",
                "issue_counters",
                "issue_state_changes",
                "issues",
            ][..]],
        )
        .await?;
    let names = tables
        .iter()
        .map(|row| row.try_get::<_, &str>(0))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(
        names,
        [
            "issue_comments",
            "issue_counters",
            "issue_state_changes",
            "issues"
        ]
    );

    database.close().await
}

async fn issue_command_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(database.client()?).await?;
    let owner = ActorHandle::new("alice".to_owned())?;
    let repository = RepositoryName::new("project".to_owned())?;
    let first = CollaborationContent::issue("First issue".to_owned(), "Do the work".to_owned())?;

    prove_creation_contract(&mut database, &owner, &repository, &first).await?;
    prove_concurrent_retry(&mut database, &owner, &repository).await?;
    prove_listing_contract(&database, &owner, &repository).await?;
    prove_lookup_contract(&database, &owner, &repository).await?;

    database.close().await
}

async fn prove_lookup_contract(
    database: &TestDatabase,
    owner: &ActorHandle,
    repository: &RepositoryName,
) -> TestResult {
    let first_number = NonZeroU64::new(1).ok_or("issue number must be positive")?;
    let first = find_issue(
        database.client()?,
        ACTOR_ID,
        owner,
        repository,
        first_number,
    )
    .await?;
    assert_eq!(first.number(), 1);
    assert_eq!(first.content().title(), "First issue");
    assert_eq!(first.content().body(), "Do the work");

    let reader = find_issue(
        database.client()?,
        OTHER_ACTOR_ID,
        owner,
        repository,
        first_number,
    )
    .await?;
    assert_eq!(reader.issue_id(), first.issue_id());

    for (actor_id, number) in [
        (
            ACTOR_ID,
            NonZeroU64::new(99).ok_or("number must be positive")?,
        ),
        (
            Uuid::new_v4(),
            NonZeroU64::new(1).ok_or("number must be positive")?,
        ),
    ] {
        let result = find_issue(database.client()?, actor_id, owner, repository, number).await;
        assert!(matches!(result, Err(FindIssueError::NotFound)));
    }
    let oversized = find_issue(
        database.client()?,
        ACTOR_ID,
        owner,
        repository,
        NonZeroU64::new(u64::MAX).ok_or("number must be positive")?,
    )
    .await;
    assert!(matches!(oversized, Err(FindIssueError::InvalidNumber)));
    Ok(())
}

async fn prove_listing_contract(
    database: &TestDatabase,
    owner: &ActorHandle,
    repository: &RepositoryName,
) -> TestResult {
    let newest = list_issues(
        database.client()?,
        ACTOR_ID,
        owner,
        repository,
        NonZeroU32::new(2).ok_or("list limit must be nonzero")?,
        None,
    )
    .await?;
    assert_eq!(
        newest
            .iter()
            .map(forge_postgres::IssueSummaryRecord::number)
            .collect::<Vec<_>>(),
        [3, 2]
    );

    let reader = list_issues(
        database.client()?,
        OTHER_ACTOR_ID,
        owner,
        repository,
        NonZeroU32::new(1).ok_or("list limit must be nonzero")?,
        None,
    )
    .await?;
    assert_eq!(reader[0].number(), 3);

    let denied = list_issues(
        database.client()?,
        Uuid::new_v4(),
        owner,
        repository,
        NonZeroU32::new(1).ok_or("list limit must be nonzero")?,
        None,
    )
    .await;
    assert!(matches!(denied, Err(ListIssuesError::PermissionDenied)));
    Ok(())
}

async fn prove_creation_contract(
    database: &mut TestDatabase,
    owner: &ActorHandle,
    repository: &RepositoryName,
    content: &CollaborationContent,
) -> TestResult {
    let first = create_issue(
        database.client_mut()?,
        ACTOR_ID,
        FIRST_KEY,
        owner,
        repository,
        content,
    )
    .await?;
    assert_accepted_audit_event(database.client()?, "issue.create").await?;
    assert_eq!(first.number(), 1);

    let replay = create_issue(
        database.client_mut()?,
        ACTOR_ID,
        FIRST_KEY,
        owner,
        repository,
        content,
    )
    .await?;
    assert_eq!(replay.issue_id(), first.issue_id());

    database
        .client()?
        .execute(
            "UPDATE issues SET created_at = to_timestamp(1777000000.9) WHERE id = $1",
            &[&first.issue_id()],
        )
        .await?;
    let fractional_timestamp = create_issue(
        database.client_mut()?,
        ACTOR_ID,
        FIRST_KEY,
        owner,
        repository,
        content,
    )
    .await?;
    assert_eq!(
        fractional_timestamp.created_at_unix_seconds(),
        1_777_000_000
    );

    let conflict = create_issue(
        database.client_mut()?,
        ACTOR_ID,
        FIRST_KEY,
        owner,
        repository,
        &CollaborationContent::issue("Changed".to_owned(), "Do the work".to_owned())?,
    )
    .await;
    assert!(matches!(
        conflict,
        Err(CreateIssueError::IdempotencyConflict)
    ));

    let denied = create_issue(
        database.client_mut()?,
        OTHER_ACTOR_ID,
        SECOND_KEY,
        owner,
        repository,
        content,
    )
    .await;
    assert!(matches!(denied, Err(CreateIssueError::PermissionDenied)));
    assert_rejected_audit_event(database.client()?, "issue.create", "permission_denied").await?;

    let second = create_issue(
        database.client_mut()?,
        ACTOR_ID,
        SECOND_KEY,
        owner,
        repository,
        &CollaborationContent::issue("Second issue".to_owned(), String::new())?,
    )
    .await?;
    assert_eq!(second.number(), 2);
    Ok(())
}

async fn prove_concurrent_retry(
    database: &mut TestDatabase,
    owner: &ActorHandle,
    repository: &RepositoryName,
) -> TestResult {
    let mut first_client = database.additional_client().await?;
    let mut second_client = database.additional_client().await?;
    let content = CollaborationContent::issue("Concurrent retry".to_owned(), String::new())?;
    let first_owner = owner.clone();
    let first_repository = repository.clone();
    let first_content = content.clone();
    let first_attempt = tokio::spawn(async move {
        create_issue(
            &mut first_client,
            ACTOR_ID,
            CONCURRENT_KEY,
            &first_owner,
            &first_repository,
            &first_content,
        )
        .await
    });
    let second_owner = owner.clone();
    let second_repository = repository.clone();
    let second_attempt = tokio::spawn(async move {
        create_issue(
            &mut second_client,
            ACTOR_ID,
            CONCURRENT_KEY,
            &second_owner,
            &second_repository,
            &content,
        )
        .await
    });
    let first_attempt = first_attempt.await??;
    let second_attempt = second_attempt.await??;
    assert_eq!(first_attempt.issue_id(), second_attempt.issue_id());
    assert_eq!(first_attempt.number(), 3);
    Ok(())
}

pub(super) async fn seed_repository(client: &tokio_postgres::Client) -> TestResult {
    client
        .execute(
            "INSERT INTO actors (id, kind, handle) VALUES \
             ($1, 'human', 'alice'), ($2, 'human', 'bob')",
            &[&ACTOR_ID, &OTHER_ACTOR_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO repositories (id, object_format, owner_actor_id, name) \
             VALUES ($1, 'sha1', $2, 'project')",
            &[&REPOSITORY_ID, &ACTOR_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO repository_permissions (repository_id, actor_id, permission) \
             VALUES ($1, $2, 'write'), ($1, $3, 'read')",
            &[&REPOSITORY_ID, &ACTOR_ID, &OTHER_ACTOR_ID],
        )
        .await?;
    Ok(())
}
