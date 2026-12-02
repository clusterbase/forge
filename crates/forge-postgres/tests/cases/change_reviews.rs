//! Revision-pinned change review persistence contracts.

use std::{
    error::Error,
    num::{NonZeroU32, NonZeroU64},
};

use forge_core::{
    ActorHandle, ChangeReviewBody, ChangeReviewDecision, CollaborationContent, GitRefName,
    RepositoryName,
};
use forge_postgres::{
    CreateChangeCommand, CreateChangeReviewCommand, CreateChangeReviewError,
    ListChangeReviewsError, ListChangeReviewsQuery, create_change, create_change_review,
    list_change_reviews, migrate,
};
use uuid::Uuid;

use crate::{
    changes::{ACTOR_ID, MOVED_HEAD_COMMIT_ID, publish, seed_repository},
    support::{TestDatabase, assert_accepted_audit_event, assert_rejected_audit_event},
};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

const REVIEW_KEY: Uuid = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0411);

#[test]
fn change_reviews_are_revision_pinned_and_idempotent() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(review_creation_contract())
}

#[test]
fn concurrent_publication_cannot_accept_a_stale_review() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(concurrent_stale_review_contract())
}

async fn concurrent_stale_review_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(&mut database).await?;
    let (owner, repository, change) = seed_change(&mut database).await?;
    let reviewer_id = crate::changes::READER_ID;
    let change_number = positive(change.number())?;
    let stale_revision = positive(1)?;
    let mut review_client = database.additional_client().await?;
    let start = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let transaction = database.client_mut()?.transaction().await?;
    transaction
        .execute(
            "SELECT id FROM repositories WHERE id = $1 FOR UPDATE",
            &[&change.repository_id()],
        )
        .await?;
    transaction
        .execute(
            "INSERT INTO change_revisions
               (change_id, repository_id, object_format, number,
                base_ref_name, base_commit_id, base_generation,
                head_ref_name, head_commit_id, head_generation)
             SELECT change_id, repository_id, object_format, 2,
               base_ref_name, base_commit_id, base_generation,
               head_ref_name, head_commit_id, head_generation
             FROM change_revisions WHERE change_id = $1 AND number = 1",
            &[&change.change_id()],
        )
        .await?;
    transaction
        .execute(
            "UPDATE changes SET updated_at = CURRENT_TIMESTAMP WHERE id = $1",
            &[&change.change_id()],
        )
        .await?;

    let review_start = std::sync::Arc::clone(&start);
    let review = tokio::spawn(async move {
        review_start.wait().await;
        create_change_review(
            &mut review_client,
            &CreateChangeReviewCommand {
                grant_actor_id: reviewer_id,
                actor_id: reviewer_id,
                idempotency_key: Uuid::new_v4(),
                owner: &owner,
                repository: &repository,
                change_number,
                revision_number: stale_revision,
                decision: ChangeReviewDecision::Approve,
                body: None,
            },
        )
        .await
    });
    start.wait().await;
    for _ in 0..10_000 {
        tokio::task::yield_now().await;
    }
    assert!(!review.is_finished(), "review must wait for publication");
    transaction.commit().await?;
    assert!(matches!(
        review.await?,
        Err(CreateChangeReviewError::StaleRevision)
    ));
    database.close().await
}

async fn review_creation_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(&mut database).await?;
    let (owner, repository, change) = seed_change(&mut database).await?;
    let reviewer_id = crate::changes::READER_ID;
    let command = CreateChangeReviewCommand {
        grant_actor_id: ACTOR_ID,
        actor_id: reviewer_id,
        idempotency_key: REVIEW_KEY,
        owner: &owner,
        repository: &repository,
        change_number: positive(change.number())?,
        revision_number: positive(change.revision().number())?,
        decision: ChangeReviewDecision::Approve,
        body: None,
    };
    let review = create_change_review(database.client_mut()?, &command).await?;
    assert_accepted_audit_event(database.client()?, "change.review.create").await?;
    assert_eq!(review.change_id(), change.change_id());
    assert_eq!(review.revision_number(), positive(1)?);
    assert_eq!(review.reviewer().as_str(), "reader");
    assert_eq!(review.decision(), ChangeReviewDecision::Approve);
    assert!(review.body().is_none());
    assert!(review.is_current());
    let replayed = create_change_review(database.client_mut()?, &command).await?;
    assert_eq!(replayed, review);
    prove_initial_failures(
        &mut database,
        &owner,
        &repository,
        &change,
        reviewer_id,
        &command,
    )
    .await?;
    publish(
        &mut database,
        3,
        "refs/heads/feature/change",
        Some(change.revision().head_commit_id()),
        MOVED_HEAD_COMMIT_ID,
    )
    .await?;
    let stale_replay = create_change_review(database.client_mut()?, &command).await?;
    assert_eq!(stale_replay.review_id(), review.review_id());
    assert!(!stale_replay.is_current());
    prove_stale_creation(&mut database, &owner, &repository, &change, reviewer_id).await?;
    let feedback = ChangeReviewBody::new("Please adjust the error path".to_owned())?;
    let requested = create_change_review(
        database.client_mut()?,
        &CreateChangeReviewCommand {
            grant_actor_id: reviewer_id,
            actor_id: reviewer_id,
            idempotency_key: Uuid::new_v4(),
            owner: &owner,
            repository: &repository,
            change_number: positive(change.number())?,
            revision_number: positive(2)?,
            decision: ChangeReviewDecision::RequestChanges,
            body: Some(&feedback),
        },
    )
    .await?;
    assert!(requested.is_current());
    prove_review_listing(
        &database,
        &owner,
        &repository,
        change.number(),
        reviewer_id,
        [&stale_replay, &requested],
    )
    .await?;
    prove_closed_change_rejection(&mut database, &owner, &repository, &change, reviewer_id).await?;
    database.close().await
}

async fn prove_closed_change_rejection(
    database: &mut TestDatabase,
    owner: &ActorHandle,
    repository: &RepositoryName,
    change: &forge_postgres::ChangeRecord,
    reviewer_id: Uuid,
) -> TestResult {
    database
        .client()?
        .execute(
            "UPDATE changes SET state = 'closed' WHERE id = $1",
            &[&change.change_id()],
        )
        .await?;
    assert!(matches!(
        create_change_review(
            database.client_mut()?,
            &CreateChangeReviewCommand {
                grant_actor_id: reviewer_id,
                actor_id: reviewer_id,
                idempotency_key: Uuid::new_v4(),
                owner,
                repository,
                change_number: positive(change.number())?,
                revision_number: positive(2)?,
                decision: ChangeReviewDecision::Approve,
                body: None,
            },
        )
        .await,
        Err(CreateChangeReviewError::NotOpen)
    ));
    Ok(())
}

async fn prove_initial_failures(
    database: &mut TestDatabase,
    owner: &ActorHandle,
    repository: &RepositoryName,
    change: &forge_postgres::ChangeRecord,
    reviewer_id: Uuid,
    original: &CreateChangeReviewCommand<'_>,
) -> TestResult {
    let body = ChangeReviewBody::new("Different input".to_owned())?;
    assert!(matches!(
        create_change_review(
            database.client_mut()?,
            &CreateChangeReviewCommand {
                grant_actor_id: original.grant_actor_id,
                actor_id: original.actor_id,
                idempotency_key: original.idempotency_key,
                owner: original.owner,
                repository: original.repository,
                change_number: original.change_number,
                revision_number: original.revision_number,
                decision: original.decision,
                body: Some(&body),
            },
        )
        .await,
        Err(CreateChangeReviewError::IdempotencyConflict)
    ));
    assert_rejected_audit_event(
        database.client()?,
        "change.review.create",
        "idempotency_conflict",
    )
    .await?;
    assert!(matches!(
        create_change_review(
            database.client_mut()?,
            &CreateChangeReviewCommand {
                grant_actor_id: ACTOR_ID,
                actor_id: ACTOR_ID,
                idempotency_key: Uuid::new_v4(),
                owner,
                repository,
                change_number: positive(change.number())?,
                revision_number: positive(change.revision().number())?,
                decision: ChangeReviewDecision::Approve,
                body: None,
            },
        )
        .await,
        Err(CreateChangeReviewError::SelfApproval)
    ));
    assert!(matches!(
        create_change_review(
            database.client_mut()?,
            &CreateChangeReviewCommand {
                grant_actor_id: reviewer_id,
                actor_id: reviewer_id,
                idempotency_key: Uuid::new_v4(),
                owner,
                repository,
                change_number: positive(change.number())?,
                revision_number: positive(change.revision().number())?,
                decision: ChangeReviewDecision::Comment,
                body: None,
            },
        )
        .await,
        Err(CreateChangeReviewError::BodyRequired)
    ));
    Ok(())
}

async fn prove_stale_creation(
    database: &mut TestDatabase,
    owner: &ActorHandle,
    repository: &RepositoryName,
    change: &forge_postgres::ChangeRecord,
    reviewer_id: Uuid,
) -> TestResult {
    let body = ChangeReviewBody::new("Late feedback".to_owned())?;
    assert!(matches!(
        create_change_review(
            database.client_mut()?,
            &CreateChangeReviewCommand {
                grant_actor_id: reviewer_id,
                actor_id: reviewer_id,
                idempotency_key: Uuid::new_v4(),
                owner,
                repository,
                change_number: positive(change.number())?,
                revision_number: positive(1)?,
                decision: ChangeReviewDecision::Comment,
                body: Some(&body),
            },
        )
        .await,
        Err(CreateChangeReviewError::StaleRevision)
    ));
    Ok(())
}

async fn prove_review_listing(
    database: &TestDatabase,
    owner: &ActorHandle,
    repository: &RepositoryName,
    change_number: u64,
    reviewer_id: Uuid,
    reviews: [&forge_postgres::ChangeReviewRecord; 2],
) -> TestResult {
    let first_page = list_change_reviews(
        database.client()?,
        &ListChangeReviewsQuery {
            actor_id: reviewer_id,
            owner,
            repository,
            change_number: positive(change_number)?,
            before: None,
            page_size: NonZeroU32::new(1).ok_or("page size must be positive")?,
        },
    )
    .await?;
    assert_eq!(first_page.reviews(), std::slice::from_ref(reviews[1]));
    assert_eq!(first_page.current_revision_number().get(), 2);
    let second_page = list_change_reviews(
        database.client()?,
        &ListChangeReviewsQuery {
            actor_id: ACTOR_ID,
            owner,
            repository,
            change_number: positive(change_number)?,
            before: first_page.next_before(),
            page_size: NonZeroU32::new(1).ok_or("page size must be positive")?,
        },
    )
    .await?;
    assert_eq!(second_page.reviews(), std::slice::from_ref(reviews[0]));
    assert_eq!(second_page.current_revision_number().get(), 2);
    assert!(second_page.next_before().is_none());
    assert!(matches!(
        list_change_reviews(
            database.client()?,
            &ListChangeReviewsQuery {
                actor_id: Uuid::new_v4(),
                owner,
                repository,
                change_number: positive(change_number)?,
                before: None,
                page_size: NonZeroU32::new(1).ok_or("page size must be positive")?,
            },
        )
        .await,
        Err(ListChangeReviewsError::NotFound)
    ));
    Ok(())
}

async fn seed_change(
    database: &mut TestDatabase,
) -> TestResult<(ActorHandle, RepositoryName, forge_postgres::ChangeRecord)> {
    let owner = ActorHandle::new("alice".to_owned())?;
    let repository = RepositoryName::new("project".to_owned())?;
    let content = CollaborationContent::change("Review this".to_owned(), String::new())?;
    let head = GitRefName::new("refs/heads/feature/change".to_owned())?;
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
    Ok((owner, repository, change))
}

fn positive(value: u64) -> TestResult<NonZeroU64> {
    NonZeroU64::new(value).ok_or_else(|| "number must be positive".into())
}
