//! Protected-ref publication and landing enforcement contracts.

use std::{error::Error, num::NonZeroU64};

use forge_core::{
    ActorHandle, ChangeReviewBody, ChangeReviewDecision, CollaborationContent, GitRefName,
    RepositoryName,
};
use forge_postgres::{
    CreateChangeCommand, CreateChangeReviewCommand, LandChangeCommand, LandChangeError,
    PublicationError, PublishRefOnlyBatch, PublishRefUpdate, create_change, create_change_review,
    land_change, migrate, publish_batch, publish_ref_only_batch,
};
use tokio_postgres::Client;
use uuid::Uuid;

use crate::{
    changes::{ACTOR_ID, READER_ID, seed_repository as seed_change_repository},
    publication_transaction::{
        FIRST_ATTEMPT_ID, FIRST_COMMIT, FIRST_SEGMENT_ID, REPOSITORY_ID, SECOND_ATTEMPT_ID,
        SECOND_COMMIT, SECOND_SEGMENT_ID, assert_attempt_active, assert_published, publication,
        seed_attempt, seed_repository as seed_publication_repository,
    },
    support::{TestDatabase, assert_rejected_audit_event},
};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

#[test]
fn protected_refs_reject_every_direct_publication_atomically() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(protected_ref_publication_contract())
}

#[test]
fn concurrent_protection_is_visible_to_waiting_publication() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(concurrent_protection_contract())
}

#[test]
fn protected_default_ref_requires_current_unblocked_approvals() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(protected_ref_landing_contract())
}

async fn protected_ref_publication_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_publication_repository(database.client()?).await?;
    let first = publication(FIRST_ATTEMPT_ID, FIRST_SEGMENT_ID, None, FIRST_COMMIT)?;
    publish_batch(database.client_mut()?, &first).await?;
    protect_main(database.client()?, REPOSITORY_ID, 1).await?;
    seed_attempt(database.client()?, SECOND_ATTEMPT_ID, SECOND_SEGMENT_ID).await?;
    let mut protected = publication(
        SECOND_ATTEMPT_ID,
        SECOND_SEGMENT_ID,
        Some(FIRST_COMMIT),
        SECOND_COMMIT,
    )?;
    protected.receipt_actor_id = Some(
        database
            .client()?
            .query_one(
                "SELECT owner_actor_id FROM repositories WHERE id = $1",
                &[&REPOSITORY_ID],
            )
            .await?
            .try_get(0)?,
    );
    protected.updates.insert(
        0,
        PublishRefUpdate {
            ref_name: GitRefName::new("refs/heads/mirror".to_owned())?,
            expected_object_id: None,
            new_object_id: Some(SECOND_COMMIT),
        },
    );
    assert!(matches!(
        publish_batch(database.client_mut()?, &protected).await,
        Err(PublicationError::ProtectedRef)
    ));
    assert_rejected_audit_event(database.client()?, "git.refs.publish", "protected_ref").await?;
    assert_rejected_publication_targets(database.client()?, 1).await?;
    assert_protected_publication_unchanged(database.client()?).await?;

    let ref_only = PublishRefOnlyBatch {
        repository_id: REPOSITORY_ID,
        attempt_id: SECOND_ATTEMPT_ID,
        receipt_actor_id: protected.receipt_actor_id,
        updates: protected.updates,
    };
    assert!(matches!(
        publish_ref_only_batch(database.client_mut()?, &ref_only).await,
        Err(PublicationError::ProtectedRef)
    ));
    assert_rejected_publication_targets(database.client()?, 2).await?;
    assert_protected_publication_unchanged(database.client()?).await?;
    database.close().await
}

async fn assert_rejected_publication_targets(client: &Client, count: i64) -> TestResult {
    let rows = client
        .query(
            "SELECT target, COUNT(*) FROM repository_audit_events \
             WHERE repository_id = $1 AND idempotency_key = $2 \
               AND operation = 'git.refs.publish' AND outcome = 'rejected' \
               AND reason = 'protected_ref' \
             GROUP BY target ORDER BY target",
            &[&REPOSITORY_ID, &SECOND_ATTEMPT_ID],
        )
        .await?;
    let targets = rows
        .iter()
        .map(|row| Ok((row.try_get::<_, String>(0)?, row.try_get::<_, i64>(1)?)))
        .collect::<Result<Vec<_>, tokio_postgres::Error>>()?;
    assert_eq!(
        targets,
        [
            ("refs/heads/main".to_owned(), count),
            ("refs/heads/mirror".to_owned(), count),
        ]
    );
    Ok(())
}

async fn concurrent_protection_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_publication_repository(database.client()?).await?;
    let first = publication(FIRST_ATTEMPT_ID, FIRST_SEGMENT_ID, None, FIRST_COMMIT)?;
    publish_batch(database.client_mut()?, &first).await?;
    seed_attempt(database.client()?, SECOND_ATTEMPT_ID, SECOND_SEGMENT_ID).await?;
    let mut publication_client = database.additional_client().await?;

    let transaction = database.client_mut()?.transaction().await?;
    transaction
        .execute(
            "SELECT id FROM repositories WHERE id = $1 FOR UPDATE",
            &[&REPOSITORY_ID],
        )
        .await?;
    transaction
        .execute(
            "INSERT INTO protected_refs (repository_id, ref_name, required_approvals) \
             VALUES ($1, 'refs/heads/main', 1)",
            &[&REPOSITORY_ID],
        )
        .await?;
    let publication = publication(
        SECOND_ATTEMPT_ID,
        SECOND_SEGMENT_ID,
        Some(FIRST_COMMIT),
        SECOND_COMMIT,
    )?;
    let start = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let publication_start = std::sync::Arc::clone(&start);
    let publishing = tokio::spawn(async move {
        publication_start.wait().await;
        publish_batch(&mut publication_client, &publication).await
    });
    start.wait().await;
    for _ in 0..10_000 {
        tokio::task::yield_now().await;
    }
    assert!(
        !publishing.is_finished(),
        "publication must wait for the policy update"
    );
    transaction.commit().await?;
    assert!(matches!(
        publishing.await?,
        Err(PublicationError::ProtectedRef)
    ));
    assert_protected_publication_unchanged(database.client()?).await?;
    database.close().await
}

async fn assert_protected_publication_unchanged(client: &Client) -> TestResult {
    assert_published(client, FIRST_COMMIT, 1, 1, 2).await?;
    assert_attempt_active(client, SECOND_ATTEMPT_ID).await?;
    let mirror_exists: bool = client
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM repository_refs \
             WHERE repository_id = $1 AND name = 'refs/heads/mirror')",
            &[&REPOSITORY_ID],
        )
        .await?
        .try_get(0)?;
    assert!(!mirror_exists);
    Ok(())
}

async fn protected_ref_landing_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_change_repository(&mut database).await?;
    let owner = ActorHandle::new("alice".to_owned())?;
    let repository = RepositoryName::new("project".to_owned())?;
    let head = GitRefName::new("refs/heads/feature/change".to_owned())?;
    let content = CollaborationContent::change("Protected landing".to_owned(), String::new())?;
    let change = create_change(
        database.client_mut()?,
        &CreateChangeCommand {
            grant_actor_id: ACTOR_ID,
            actor_id: ACTOR_ID,
            idempotency_key: Uuid::new_v4(),
            owner: &owner,
            repository: &repository,
            content: &content,
            base_ref_name: None,
            head_ref_name: &head,
            issue_links: &[],
        },
    )
    .await?;
    protect_main(database.client()?, change.repository_id(), 2).await?;
    let command = landing(&owner, &repository, &change)?;
    assert_landing_blocked(&mut database, &command).await?;
    prove_review_decisions(&mut database, &owner, &repository, &change, &command).await?;
    database.close().await
}

async fn prove_review_decisions(
    database: &mut TestDatabase,
    owner: &ActorHandle,
    repository: &RepositoryName,
    change: &forge_postgres::ChangeRecord,
    command: &LandChangeCommand<'_>,
) -> TestResult {
    let target = ReviewTarget {
        owner,
        repository,
        change,
    };
    let second_reviewer = Uuid::new_v4();
    database
        .client()?
        .execute(
            "INSERT INTO actors (id, kind, handle) VALUES ($1, 'human', 'reviewer-two')",
            &[&second_reviewer],
        )
        .await?;
    database
        .client()?
        .execute(
            "INSERT INTO repository_permissions (repository_id, actor_id, permission) \
             VALUES ($1, $2, 'read')",
            &[&change.repository_id(), &second_reviewer],
        )
        .await?;
    review_change(
        database,
        &target,
        READER_ID,
        ChangeReviewDecision::Approve,
        None,
    )
    .await?;
    assert_landing_blocked(database, command).await?;
    review_change(
        database,
        &target,
        second_reviewer,
        ChangeReviewDecision::Approve,
        None,
    )
    .await?;
    let feedback = ChangeReviewBody::new("Please revise this change".to_owned())?;
    review_change(
        database,
        &target,
        READER_ID,
        ChangeReviewDecision::RequestChanges,
        Some(&feedback),
    )
    .await?;
    assert_landing_blocked(database, command).await?;
    review_change(
        database,
        &target,
        READER_ID,
        ChangeReviewDecision::Approve,
        None,
    )
    .await?;
    land_change(database.client_mut()?, command).await?;
    Ok(())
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
        number: NonZeroU64::new(change.number()).ok_or("change number must be positive")?,
        expected_revision_number: NonZeroU64::new(change.revision().number())
            .ok_or("revision number must be positive")?,
        slices: &[],
    })
}

async fn assert_landing_blocked(
    database: &mut TestDatabase,
    command: &LandChangeCommand<'_>,
) -> TestResult {
    assert!(matches!(
        land_change(database.client_mut()?, command).await,
        Err(LandChangeError::ProtectedRefReviewRequired)
    ));
    Ok(())
}

struct ReviewTarget<'a> {
    owner: &'a ActorHandle,
    repository: &'a RepositoryName,
    change: &'a forge_postgres::ChangeRecord,
}

async fn review_change(
    database: &mut TestDatabase,
    target: &ReviewTarget<'_>,
    reviewer_id: Uuid,
    decision: ChangeReviewDecision,
    body: Option<&ChangeReviewBody>,
) -> TestResult {
    create_change_review(
        database.client_mut()?,
        &CreateChangeReviewCommand {
            grant_actor_id: reviewer_id,
            actor_id: reviewer_id,
            idempotency_key: Uuid::new_v4(),
            owner: target.owner,
            repository: target.repository,
            change_number: NonZeroU64::new(target.change.number())
                .ok_or("change number must be positive")?,
            revision_number: NonZeroU64::new(target.change.revision().number())
                .ok_or("revision number must be positive")?,
            decision,
            body,
        },
    )
    .await?;
    Ok(())
}

async fn protect_main(client: &Client, repository_id: Uuid, approvals: i16) -> TestResult {
    client
        .execute(
            "INSERT INTO protected_refs (repository_id, ref_name, required_approvals) \
             VALUES ($1, 'refs/heads/main', $2)",
            &[&repository_id, &approvals],
        )
        .await?;
    Ok(())
}
