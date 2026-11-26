use std::{error::Error, num::NonZeroU32};

use forge_core::{ActorHandle, RepositoryAuditOperation, RepositoryName};
use forge_postgres::{
    MAX_REPOSITORY_EVENT_BATCH, ReadRepositoryEventsError, RepositoryEventQuery, migrate,
    read_repository_events,
};
use uuid::Uuid;

use crate::support::{TestDatabase, insert_test_repository};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

#[test]
fn repository_events_replay_oldest_first_from_a_stable_checkpoint() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(replay_contract())
}

#[test]
fn repository_event_checkpoints_require_current_access_and_valid_positions() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(checkpoint_failure_contract())
}

async fn replay_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    let repository_id = Uuid::new_v4();
    insert_test_repository(database.client()?, repository_id).await?;
    let actor_id = authorize_owner(database.client()?, repository_id).await?;
    seed_events(database.client()?, repository_id, actor_id).await?;
    let owner = ActorHandle::new("test-owner".to_owned())?;
    let repository = RepositoryName::new(format!("repository-{repository_id}"))?;
    let first = read_repository_events(
        database.client()?,
        actor_id,
        &owner,
        &repository,
        query(0, None, 2)?,
    )
    .await?;
    assert_eq!(first.repository_id(), repository_id);
    assert_eq!(first.events().len(), 2);
    assert_eq!(
        first.events()[0].operation(),
        RepositoryAuditOperation::CreateIssue
    );
    assert_eq!(
        first.events()[1].operation(),
        RepositoryAuditOperation::CreateChangeReview
    );
    assert!(!first.is_caught_up());
    insert_event(
        database.client()?,
        repository_id,
        actor_id,
        "issue.comment.create",
    )
    .await?;

    let final_batch = read_repository_events(
        database.client()?,
        actor_id,
        &owner,
        &repository,
        query(first.resume_after(), Some(first.high_water()), 2)?,
    )
    .await?;
    assert_eq!(final_batch.events().len(), 1);
    assert_eq!(
        final_batch.events()[0].operation(),
        RepositoryAuditOperation::SetProtectedRef
    );
    assert!(final_batch.is_caught_up());
    assert_eq!(final_batch.resume_after(), first.high_water());
    let live_tail = read_repository_events(
        database.client()?,
        actor_id,
        &owner,
        &repository,
        query(final_batch.resume_after(), None, 1)?,
    )
    .await?;
    assert_eq!(live_tail.events().len(), 1);
    assert_eq!(
        live_tail.events()[0].operation(),
        RepositoryAuditOperation::CreateIssueComment
    );
    database.close().await
}

async fn checkpoint_failure_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    let repository_id = Uuid::new_v4();
    insert_test_repository(database.client()?, repository_id).await?;
    let actor_id = authorize_owner(database.client()?, repository_id).await?;
    let owner = ActorHandle::new("test-owner".to_owned())?;
    let repository = RepositoryName::new(format!("repository-{repository_id}"))?;
    let limit = 1;
    let empty = read_repository_events(
        database.client()?,
        actor_id,
        &owner,
        &repository,
        query(0, None, limit)?,
    )
    .await?;
    assert_eq!(empty.high_water(), 0);
    assert!(empty.events().is_empty());
    assert!(empty.is_caught_up());

    database
        .client()?
        .execute(
            "DELETE FROM repository_permissions WHERE repository_id = $1 AND actor_id = $2",
            &[&repository_id, &actor_id],
        )
        .await?;
    let denied = read_repository_events(
        database.client()?,
        actor_id,
        &owner,
        &repository,
        query(0, None, limit)?,
    )
    .await;
    assert!(matches!(
        denied,
        Err(ReadRepositoryEventsError::PermissionDenied)
    ));
    authorize_actor(database.client()?, repository_id, actor_id).await?;
    let invalid = read_repository_events(
        database.client()?,
        actor_id,
        &owner,
        &repository,
        query(1, None, limit)?,
    )
    .await;
    assert!(matches!(
        invalid,
        Err(ReadRepositoryEventsError::InvalidCursor)
    ));
    let excessive = read_repository_events(
        database.client()?,
        actor_id,
        &owner,
        &repository,
        query(0, None, MAX_REPOSITORY_EVENT_BATCH + 1)?,
    )
    .await;
    assert!(matches!(
        excessive,
        Err(ReadRepositoryEventsError::LimitExceeded {
            maximum: MAX_REPOSITORY_EVENT_BATCH
        })
    ));
    database.close().await
}

async fn authorize_owner(
    client: &tokio_postgres::Client,
    repository_id: Uuid,
) -> Result<Uuid, tokio_postgres::Error> {
    let actor_id = client
        .query_one(
            "SELECT owner_actor_id FROM repositories WHERE id = $1",
            &[&repository_id],
        )
        .await?
        .try_get(0)?;
    authorize_actor(client, repository_id, actor_id).await?;
    Ok(actor_id)
}

async fn authorize_actor(
    client: &tokio_postgres::Client,
    repository_id: Uuid,
    actor_id: Uuid,
) -> Result<(), tokio_postgres::Error> {
    client
        .execute(
            "INSERT INTO repository_permissions (repository_id, actor_id, permission) \
             VALUES ($1, $2, 'write')",
            &[&repository_id, &actor_id],
        )
        .await?;
    Ok(())
}

fn query(after: u64, through: Option<u64>, limit: u32) -> TestResult<RepositoryEventQuery> {
    Ok(RepositoryEventQuery {
        after,
        through,
        limit: NonZeroU32::new(limit).ok_or("positive event batch")?,
    })
}

async fn seed_events(
    client: &tokio_postgres::Client,
    repository_id: Uuid,
    actor_id: Uuid,
) -> Result<(), tokio_postgres::Error> {
    for (operation, outcome, reason) in [
        ("issue.create", "accepted", None),
        ("change.review.create", "rejected", Some("stale_revision")),
        ("protected.ref.set", "accepted", None),
    ] {
        client
            .execute(
                "INSERT INTO repository_audit_events \
                 (repository_id, actor_id, operation, outcome, target, reason) \
                 VALUES ($1, $2, $3, $4, $3, $5)",
                &[&repository_id, &actor_id, &operation, &outcome, &reason],
            )
            .await?;
    }
    Ok(())
}

async fn insert_event(
    client: &tokio_postgres::Client,
    repository_id: Uuid,
    actor_id: Uuid,
    operation: &str,
) -> Result<(), tokio_postgres::Error> {
    client
        .execute(
            "INSERT INTO repository_audit_events \
             (repository_id, actor_id, operation, outcome, target) \
             VALUES ($1, $2, $3, 'accepted', $3)",
            &[&repository_id, &actor_id, &operation],
        )
        .await?;
    Ok(())
}
