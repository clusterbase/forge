// Repository audit-history integration tests.

use std::{error::Error, io};

use crate::support::{TestDatabase, insert_test_repository};
use forge_core::{ActorHandle, RepositoryAuditOperation, RepositoryAuditOutcome, RepositoryName};
use forge_postgres::{ListRepositoryAuditError, list_repository_audit_events, migrate};
use std::num::{NonZeroU32, NonZeroU64};
use tokio_postgres::error::SqlState;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

#[test]
fn audit_history_is_repository_scoped_and_append_only() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(audit_schema_contract())
}

#[test]
fn audit_history_is_bounded_stable_and_authorization_aware() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(audit_read_contract())
}

async fn audit_schema_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    let client = database.client()?;
    let repository_id = Uuid::new_v4();
    insert_test_repository(client, repository_id).await?;
    let actor_id: Uuid = client
        .query_one(
            "SELECT owner_actor_id FROM repositories WHERE id = $1",
            &[&repository_id],
        )
        .await?
        .try_get(0)?;

    let sequence: i64 = client
        .query_one(
            "INSERT INTO repository_audit_events \
             (repository_id, actor_id, operation, outcome, target, idempotency_key) \
             VALUES ($1, $2, 'issue.create', 'accepted', 'issue:1', $3) \
             RETURNING sequence",
            &[&repository_id, &actor_id, &Uuid::new_v4()],
        )
        .await?
        .try_get(0)?;
    assert!(sequence > 0);

    let update = client
        .execute(
            "UPDATE repository_audit_events SET target = 'issue:2' WHERE sequence = $1",
            &[&sequence],
        )
        .await;
    let Err(update) = update else {
        return Err(io::Error::other("audit event update unexpectedly succeeded").into());
    };
    assert_eq!(update.code(), Some(&SqlState::RAISE_EXCEPTION));

    let delete = client
        .execute(
            "DELETE FROM repository_audit_events WHERE sequence = $1",
            &[&sequence],
        )
        .await;
    let Err(delete) = delete else {
        return Err(io::Error::other("audit event deletion unexpectedly succeeded").into());
    };
    assert_eq!(delete.code(), Some(&SqlState::RAISE_EXCEPTION));

    database.close().await
}

async fn audit_read_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    let client = database.client()?;
    let repository_id = Uuid::new_v4();
    insert_test_repository(client, repository_id).await?;
    let actor_id: Uuid = client
        .query_one(
            "SELECT owner_actor_id FROM repositories WHERE id = $1",
            &[&repository_id],
        )
        .await?
        .try_get(0)?;
    client
        .execute(
            "INSERT INTO repository_permissions (repository_id, actor_id, permission) \
             VALUES ($1, $2, 'write')",
            &[&repository_id, &actor_id],
        )
        .await?;
    let keys = seed_audit_events(client, repository_id, actor_id).await?;
    assert_audit_pages(client, repository_id, actor_id, keys).await?;
    assert_audit_read_failures(client, repository_id, actor_id).await?;

    database.close().await
}

async fn seed_audit_events(
    client: &tokio_postgres::Client,
    repository_id: Uuid,
    actor_id: Uuid,
) -> TestResult<[Uuid; 3]> {
    let keys = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
    for (operation, outcome, target, reason, key) in [
        ("issue.create", "accepted", "issue:1", None, keys[0]),
        (
            "change.review.create",
            "rejected",
            "change:2",
            Some("stale_revision"),
            keys[1],
        ),
        (
            "protected.ref.set",
            "accepted",
            "ref:refs/heads/main",
            None,
            keys[2],
        ),
    ] {
        client
            .execute(
                "INSERT INTO repository_audit_events \
                 (repository_id, actor_id, operation, outcome, target, reason, idempotency_key) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
                &[
                    &repository_id,
                    &actor_id,
                    &operation,
                    &outcome,
                    &target,
                    &reason,
                    &key,
                ],
            )
            .await?;
    }
    Ok(keys)
}

async fn assert_audit_pages(
    client: &tokio_postgres::Client,
    repository_id: Uuid,
    actor_id: Uuid,
    keys: [Uuid; 3],
) -> TestResult {
    let owner = ActorHandle::new("test-owner".to_owned())?;
    let repository = RepositoryName::new(format!("repository-{repository_id}"))?;
    let page = list_repository_audit_events(
        client,
        actor_id,
        &owner,
        &repository,
        NonZeroU32::new(2).ok_or("positive page size")?,
        None,
    )
    .await?;
    assert_eq!(page.events().len(), 2);
    assert_eq!(page.events()[0].actor_id(), actor_id);
    assert_eq!(
        page.events()[0].operation(),
        RepositoryAuditOperation::SetProtectedRef
    );
    assert_eq!(page.events()[1].outcome(), RepositoryAuditOutcome::Rejected);
    assert_eq!(page.events()[1].reason(), Some("stale_revision"));
    assert_eq!(page.events()[1].idempotency_key(), Some(keys[1]));
    let before = page.next_before().ok_or("missing next audit cursor")?;
    let final_page = list_repository_audit_events(
        client,
        actor_id,
        &owner,
        &repository,
        NonZeroU32::new(2).ok_or("positive page size")?,
        Some(before),
    )
    .await?;
    assert_eq!(final_page.events().len(), 1);
    assert_eq!(final_page.events()[0].target(), "issue:1");
    assert_eq!(final_page.next_before(), None);
    Ok(())
}

async fn assert_audit_read_failures(
    client: &tokio_postgres::Client,
    repository_id: Uuid,
    actor_id: Uuid,
) -> TestResult {
    let owner = ActorHandle::new("test-owner".to_owned())?;
    let repository = RepositoryName::new(format!("repository-{repository_id}"))?;
    let denied = list_repository_audit_events(
        client,
        Uuid::new_v4(),
        &owner,
        &repository,
        NonZeroU32::new(1).ok_or("positive page size")?,
        None,
    )
    .await;
    assert!(matches!(
        denied,
        Err(ListRepositoryAuditError::PermissionDenied)
    ));

    let overflow = NonZeroU64::new(u64::MAX).ok_or("nonzero cursor")?;
    let invalid = list_repository_audit_events(
        client,
        actor_id,
        &owner,
        &repository,
        NonZeroU32::new(1).ok_or("positive page size")?,
        Some(overflow),
    )
    .await;
    assert!(matches!(
        invalid,
        Err(ListRepositoryAuditError::InvalidCursor)
    ));
    Ok(())
}
