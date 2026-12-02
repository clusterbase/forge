//! Explicit PR lifecycle receipts are durable.
use super::changes::{ACTOR_ID, READER_ID, publish, seed_repository};
use crate::support::TestDatabase;
use forge_core::{
    ActorHandle, ChangeState, CollaborationContent, GitObjectId, GitRefName, RepositoryName,
};
use forge_postgres::migrate;
use forge_postgres::{
    CreateChangeCommand, SetChangeStateCommand, SetChangeStateError, create_change, find_change,
    set_change_state,
};
use std::error::Error;
use std::num::NonZeroU64;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

#[test]
fn change_state_receipts_are_persisted() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let mut database = TestDatabase::start(&[]).await?;
            migrate(database.client_mut()?).await?;
            let row = database
                .client()?
                .query_one("SELECT to_regclass('change_state_changes')::TEXT", &[])
                .await?;
            assert_eq!(
                row.try_get::<_, Option<&str>>(0)?,
                Some("change_state_changes")
            );
            database.close().await
        })
}

#[test]
fn close_and_reopen_preserve_receipts_and_refresh_closed_pushes() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(lifecycle_contract())
}

async fn lifecycle_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(&mut database).await?;
    let owner = ActorHandle::new("alice".to_owned())?;
    let repository = RepositoryName::new("project".to_owned())?;
    let number = NonZeroU64::new(1).ok_or("positive number")?;
    let head = GitRefName::new("refs/heads/feature/change".to_owned())?;
    create_change(
        database.client_mut()?,
        &CreateChangeCommand {
            grant_actor_id: ACTOR_ID,
            actor_id: ACTOR_ID,
            idempotency_key: Uuid::new_v4(),
            owner: &owner,
            repository: &repository,
            content: &CollaborationContent::change("Lifecycle".to_owned(), String::new())?,
            base_ref_name: None,
            head_ref_name: &head,
            issue_links: &[],
        },
    )
    .await?;
    let close = SetChangeStateCommand {
        grant_actor_id: ACTOR_ID,
        actor_id: ACTOR_ID,
        idempotency_key: Uuid::new_v4(),
        owner: &owner,
        repository: &repository,
        change_number: number,
        state: ChangeState::Closed,
    };
    seed_approval(&database).await?;
    let receipt = prove_close_receipt(&mut database, &close).await?;
    publish(
        &mut database,
        3,
        "refs/heads/feature/change",
        Some(GitObjectId::from_sha1([2; 20])),
        GitObjectId::from_sha1([3; 20]),
    )
    .await?;
    let closed = find_change(database.client()?, ACTOR_ID, &owner, &repository, number).await?;
    assert_eq!(closed.state(), ChangeState::Closed);
    assert_eq!(closed.revision().number(), 1);
    let reopen = SetChangeStateCommand {
        idempotency_key: Uuid::new_v4(),
        state: ChangeState::Open,
        ..close
    };
    set_change_state(database.client_mut()?, &reopen).await?;
    let current = find_change(database.client()?, ACTOR_ID, &owner, &repository, number).await?;
    assert_eq!(current.state(), ChangeState::Open);
    assert_eq!(current.revision().number(), 2);
    assert_eq!(
        current.revision().head_commit_id(),
        GitObjectId::from_sha1([3; 20])
    );
    assert_eq!(
        set_change_state(database.client_mut()?, &close).await?,
        receipt
    );
    assert_eq!(
        find_change(database.client()?, ACTOR_ID, &owner, &repository, number)
            .await?
            .state(),
        ChangeState::Open
    );
    prove_stale_approval(&database, &reopen).await?;
    prove_unchanged_reopen(&mut database, &reopen).await?;
    prove_concurrent_retry(&mut database, &close).await?;
    prove_missing_source(&mut database, &close).await?;
    prove_terminal_landing(&mut database, &reopen).await?;
    database.close().await
}

async fn prove_close_receipt(
    database: &mut TestDatabase,
    close: &SetChangeStateCommand<'_>,
) -> TestResult<forge_postgres::ChangeStateChangeRecord> {
    let receipt = set_change_state(database.client_mut()?, close).await?;
    assert_eq!(receipt.state, ChangeState::Closed);
    assert_eq!(
        set_change_state(database.client_mut()?, close).await?,
        receipt
    );
    assert!(matches!(
        set_change_state(
            database.client_mut()?,
            &SetChangeStateCommand {
                state: ChangeState::Open,
                ..*close
            }
        )
        .await,
        Err(SetChangeStateError::IdempotencyConflict)
    ));
    assert!(matches!(
        set_change_state(
            database.client_mut()?,
            &SetChangeStateCommand {
                grant_actor_id: READER_ID,
                actor_id: READER_ID,
                ..*close
            }
        )
        .await,
        Err(SetChangeStateError::NotFound)
    ));

    crate::support::assert_accepted_audit_event(database.client()?, "change.close").await?;
    crate::support::assert_rejected_audit_event(
        database.client()?,
        "change.reopen",
        "idempotency_conflict",
    )
    .await?;
    Ok(receipt)
}

async fn prove_missing_source(
    database: &mut TestDatabase,
    command: &SetChangeStateCommand<'_>,
) -> TestResult {
    set_change_state(
        database.client_mut()?,
        &SetChangeStateCommand {
            idempotency_key: Uuid::new_v4(),
            state: ChangeState::Closed,
            ..*command
        },
    )
    .await?;
    let client = database.client()?;
    client
        .execute(
            "DELETE FROM repository_refs WHERE name = 'refs/heads/feature/change'",
            &[],
        )
        .await?;
    assert!(matches!(
        set_change_state(
            database.client_mut()?,
            &SetChangeStateCommand {
                idempotency_key: Uuid::new_v4(),
                state: ChangeState::Open,
                ..*command
            }
        )
        .await,
        Err(SetChangeStateError::MissingRefs)
    ));
    assert_eq!(
        find_change(
            database.client()?,
            ACTOR_ID,
            command.owner,
            command.repository,
            command.change_number
        )
        .await?
        .state(),
        ChangeState::Closed
    );
    database.client()?.execute(
        "INSERT INTO repository_refs (repository_id, name, object_format, object_id, generation)
         SELECT repository_id, head_ref_name, object_format, head_commit_id, head_generation
         FROM change_revisions WHERE change_id = (SELECT id FROM changes WHERE number = 1)
         ORDER BY number DESC LIMIT 1", &[],
    ).await?;
    set_change_state(
        database.client_mut()?,
        &SetChangeStateCommand {
            idempotency_key: Uuid::new_v4(),
            state: ChangeState::Open,
            ..*command
        },
    )
    .await?;
    Ok(())
}

async fn prove_terminal_landing(
    database: &mut TestDatabase,
    command: &SetChangeStateCommand<'_>,
) -> TestResult {
    use forge_postgres::{LandChangeCommand, land_change};
    land_change(
        database.client_mut()?,
        &LandChangeCommand {
            prepared_merge: None,
            grant_actor_id: ACTOR_ID,
            actor_id: ACTOR_ID,
            idempotency_key: Uuid::new_v4(),
            owner: command.owner,
            repository: command.repository,
            number: command.change_number,
            expected_revision_number: NonZeroU64::new(2).ok_or("positive revision")?,
            slices: &[],
        },
    )
    .await?;
    for state in [ChangeState::Open, ChangeState::Closed] {
        assert!(matches!(
            set_change_state(
                database.client_mut()?,
                &SetChangeStateCommand {
                    idempotency_key: Uuid::new_v4(),
                    state,
                    ..*command
                }
            )
            .await,
            Err(SetChangeStateError::Landed)
        ));
    }
    // A past reopen receipt remains replayable without changing the terminal state.
    set_change_state(database.client_mut()?, command).await?;
    assert_eq!(
        find_change(
            database.client()?,
            ACTOR_ID,
            command.owner,
            command.repository,
            command.change_number
        )
        .await?
        .state(),
        ChangeState::Landed
    );
    Ok(())
}

async fn prove_concurrent_retry(
    database: &mut TestDatabase,
    command: &SetChangeStateCommand<'_>,
) -> TestResult {
    let close = SetChangeStateCommand {
        idempotency_key: Uuid::new_v4(),
        state: ChangeState::Closed,
        ..*command
    };
    let mut tasks = Vec::new();
    for _ in 0..2 {
        let mut client = database.additional_client().await?;
        let owner = command.owner.clone();
        let repository = command.repository.clone();
        let actor_id = close.actor_id;
        let key = close.idempotency_key;
        let number = close.change_number;
        tasks.push(tokio::spawn(async move {
            set_change_state(
                &mut client,
                &SetChangeStateCommand {
                    grant_actor_id: actor_id,
                    actor_id,
                    idempotency_key: key,
                    owner: &owner,
                    repository: &repository,
                    change_number: number,
                    state: ChangeState::Closed,
                },
            )
            .await
        }));
    }
    let first = tasks.remove(0);
    let second = tasks.remove(0);
    let (a, b) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        Ok::<_, Box<dyn Error + Send + Sync>>((first.await??, second.await??))
    })
    .await??;
    assert_eq!(a, b);
    let count: i64 = database.client()?.query_one(
        "SELECT COUNT(*) FROM change_state_changes WHERE actor_id = $1 AND idempotency_key = $2",
        &[&command.actor_id, &close.idempotency_key],
    ).await?.try_get(0)?;
    assert_eq!(count, 1);
    Ok(())
}

async fn prove_unchanged_reopen(
    database: &mut TestDatabase,
    command: &SetChangeStateCommand<'_>,
) -> TestResult {
    set_change_state(
        database.client_mut()?,
        &SetChangeStateCommand {
            idempotency_key: Uuid::new_v4(),
            ..*command
        },
    )
    .await?;
    assert_eq!(
        find_change(
            database.client()?,
            ACTOR_ID,
            command.owner,
            command.repository,
            command.change_number
        )
        .await?
        .revision()
        .number(),
        2
    );
    Ok(())
}

async fn seed_approval(database: &TestDatabase) -> TestResult {
    database.client()?.execute(
        "INSERT INTO change_reviews (id, change_id, revision_number, reviewer_actor_id, idempotency_key, decision, body)
         SELECT $1, id, 1, $2, $3, 'approve', '' FROM changes WHERE number = 1",
        &[&Uuid::new_v4(), &READER_ID, &Uuid::new_v4()],
    ).await?;
    Ok(())
}

async fn prove_stale_approval(
    database: &TestDatabase,
    command: &SetChangeStateCommand<'_>,
) -> TestResult {
    use forge_postgres::{ListChangeReviewsQuery, list_change_reviews};
    let page = list_change_reviews(
        database.client()?,
        &ListChangeReviewsQuery {
            actor_id: ACTOR_ID,
            owner: command.owner,
            repository: command.repository,
            change_number: command.change_number,
            page_size: std::num::NonZeroU32::new(10).ok_or("positive limit")?,
            before: None,
        },
    )
    .await?;
    assert_eq!(page.reviews().len(), 1);
    assert!(!page.reviews()[0].is_current());
    assert_eq!(page.current_revision_number().get(), 2);
    Ok(())
}

#[test]
fn reopening_a_round_trip_branch_captures_a_mergeable_generation() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(round_trip_contract())
}

async fn round_trip_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(&mut database).await?;
    let owner = ActorHandle::new("alice".to_owned())?;
    let repository = RepositoryName::new("project".to_owned())?;
    let number = NonZeroU64::new(1).ok_or("positive number")?;
    create_change(
        database.client_mut()?,
        &CreateChangeCommand {
            grant_actor_id: ACTOR_ID,
            actor_id: ACTOR_ID,
            idempotency_key: Uuid::new_v4(),
            owner: &owner,
            repository: &repository,
            content: &CollaborationContent::change("Round trip".to_owned(), String::new())?,
            base_ref_name: None,
            head_ref_name: &GitRefName::new("refs/heads/feature/change".to_owned())?,
            issue_links: &[],
        },
    )
    .await?;
    let close = SetChangeStateCommand {
        grant_actor_id: ACTOR_ID,
        actor_id: ACTOR_ID,
        idempotency_key: Uuid::new_v4(),
        owner: &owner,
        repository: &repository,
        change_number: number,
        state: ChangeState::Closed,
    };
    set_change_state(database.client_mut()?, &close).await?;
    let initial = GitObjectId::from_sha1([2; 20]);
    let edited = GitObjectId::from_sha1([3; 20]);
    for (generation, previous, next) in [(3, initial, edited), (4, edited, initial)] {
        publish(
            &mut database,
            generation,
            "refs/heads/feature/change",
            Some(previous),
            next,
        )
        .await?;
    }
    set_change_state(
        database.client_mut()?,
        &SetChangeStateCommand {
            idempotency_key: Uuid::new_v4(),
            state: ChangeState::Open,
            ..close
        },
    )
    .await?;
    let current = find_change(database.client()?, ACTOR_ID, &owner, &repository, number).await?;
    assert_eq!(
        current.revision().number(),
        2,
        "reopen must capture the new publication generation"
    );
    assert_eq!(current.revision().head_generation(), 4);
    forge_postgres::land_change(
        database.client_mut()?,
        &forge_postgres::LandChangeCommand {
            prepared_merge: None,
            grant_actor_id: ACTOR_ID,
            actor_id: ACTOR_ID,
            idempotency_key: Uuid::new_v4(),
            owner: &owner,
            repository: &repository,
            number,
            expected_revision_number: NonZeroU64::new(2).ok_or("positive revision")?,
            slices: &[],
        },
    )
    .await?;
    database.close().await
}
