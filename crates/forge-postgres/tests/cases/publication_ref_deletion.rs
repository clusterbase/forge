//! Transactional ref-deletion integration tests.

use crate::{
    publication_transaction::{
        FIRST_ATTEMPT_ID, FIRST_COMMIT, FIRST_SEGMENT_ID, REPOSITORY_ID, SECOND_ATTEMPT_ID,
        SECOND_SEGMENT_ID, publication, seed_attempt, seed_repository,
    },
    support::TestDatabase,
};
use forge_core::GitRefName;
use forge_postgres::{
    PublicationError, PublishRefOnlyBatch, PublishRefUpdate, migrate, publish_batch,
    publish_ref_only_batch,
};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const TEST_OWNER_ID: Uuid = Uuid::from_u128(0x9000_0000_0000_0000_0000_0000_0000_0001);

#[test]
fn ref_deletion_removes_only_the_ref_and_retains_immutable_objects() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(ref_deletion_contract())
}

#[test]
fn publication_rejects_a_ref_transition_with_no_expected_or_new_object() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(no_op_ref_transition_contract())
}

async fn ref_deletion_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(database.client()?).await?;
    let first = publication(FIRST_ATTEMPT_ID, FIRST_SEGMENT_ID, None, FIRST_COMMIT)?;
    publish_batch(database.client_mut()?, &first).await?;
    seed_attempt(database.client()?, SECOND_ATTEMPT_ID, SECOND_SEGMENT_ID).await?;
    let deletion = PublishRefOnlyBatch {
        repository_id: REPOSITORY_ID,
        attempt_id: SECOND_ATTEMPT_ID,
        receipt_actor_id: Some(TEST_OWNER_ID),
        updates: vec![PublishRefUpdate {
            ref_name: GitRefName::new("refs/heads/main".to_owned())?,
            expected_object_id: Some(FIRST_COMMIT),
            new_object_id: None,
        }],
    };

    let receipt = publish_ref_only_batch(database.client_mut()?, &deletion).await?;

    assert_eq!(receipt.generation(), 2);
    let counts = database
        .client()?
        .query_one(
            "SELECT \
                (SELECT COUNT(*) FROM repository_refs WHERE repository_id = $1), \
                (SELECT COUNT(*) FROM segments WHERE repository_id = $1), \
                (SELECT COUNT(*) FROM object_locations WHERE repository_id = $1)",
            &[&REPOSITORY_ID],
        )
        .await?;
    assert_eq!(counts.try_get::<_, i64>(0)?, 0);
    assert_eq!(counts.try_get::<_, i64>(1)?, 1);
    assert_eq!(counts.try_get::<_, i64>(2)?, 2);
    let invalid_receipt = database
        .client()?
        .execute(
            "UPDATE publication_receipt_refs SET previous_object_id = NULL \
             WHERE repository_id = $1 AND publication_attempt_id = $2",
            &[&REPOSITORY_ID, &SECOND_ATTEMPT_ID],
        )
        .await;
    let database_error = invalid_receipt
        .err()
        .and_then(|error| error.as_db_error().cloned())
        .ok_or("receipt transition constraint accepted two absent object IDs")?;
    assert_eq!(
        database_error.constraint(),
        Some("publication_receipt_refs_object_transition")
    );
    database.close().await
}

async fn no_op_ref_transition_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(database.client()?).await?;
    let invalid = PublishRefOnlyBatch {
        repository_id: REPOSITORY_ID,
        attempt_id: FIRST_ATTEMPT_ID,
        receipt_actor_id: Some(TEST_OWNER_ID),
        updates: vec![PublishRefUpdate {
            ref_name: GitRefName::new("refs/heads/missing".to_owned())?,
            expected_object_id: None,
            new_object_id: None,
        }],
    };

    let error = publish_ref_only_batch(database.client_mut()?, &invalid)
        .await
        .err()
        .ok_or("ref transition without object IDs was accepted")?;

    assert!(matches!(error, PublicationError::InvalidRefTransition));
    let state = database
        .client()?
        .query_one(
            "SELECT attempt.state, \
                (SELECT COUNT(*) FROM publication_generations WHERE repository_id = $1), \
                (SELECT COUNT(*) FROM repository_refs WHERE repository_id = $1), \
                (SELECT COUNT(*) FROM publication_receipts WHERE repository_id = $1) \
             FROM publication_attempts AS attempt \
             WHERE attempt.repository_id = $1 AND attempt.id = $2",
            &[&REPOSITORY_ID, &FIRST_ATTEMPT_ID],
        )
        .await?;
    assert_eq!(state.try_get::<_, &str>(0)?, "active");
    assert_eq!(state.try_get::<_, i64>(1)?, 0);
    assert_eq!(state.try_get::<_, i64>(2)?, 0);
    assert_eq!(state.try_get::<_, i64>(3)?, 0);
    database.close().await
}
