// Publication-attempt lifecycle integration tests.

use std::error::Error;

use crate::support::{TestDatabase, insert_test_repository};
use forge_postgres::{
    MAX_PUBLICATION_MAINTENANCE_BATCH, PublicationAttemptError, PublicationAttemptStart,
    expire_stale_publication_attempts, fail_publication_attempt, migrate,
    protect_publication_upload, quarantine_unpublished_uploads, renew_publication_attempt,
    start_publication_attempt,
};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

const REPOSITORY_ID: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0081);
const MISSING_REPOSITORY_ID: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0082);
const ATTEMPT_ID: Uuid = Uuid::from_u128(0x2000_0000_0000_0000_0000_0000_0000_0081);
const COMMAND_CHECKSUM: [u8; 32] = [1; 32];
const RECOVERY_ATTEMPT_ID: Uuid = Uuid::from_u128(0x2000_0000_0000_0000_0000_0000_0000_0083);

#[test]
fn attempt_lifecycle_is_repository_scoped_and_terminal() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(attempt_lifecycle_contract())
}

#[test]
fn stale_attempts_expire_before_their_uploads_enter_quarantine() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(stale_attempt_recovery_contract())
}

async fn stale_attempt_recovery_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    insert_test_repository(database.client()?, REPOSITORY_ID).await?;
    let attempt = match start_publication_attempt(
        database.client()?,
        REPOSITORY_ID,
        RECOVERY_ATTEMPT_ID,
        COMMAND_CHECKSUM,
    )
    .await?
    {
        PublicationAttemptStart::Started(attempt) => attempt,
        PublicationAttemptStart::Published(_) => {
            return Err("new attempt was already published".into());
        }
    };
    let object_key = format!("{}segments/recovery", attempt.upload_key_prefix());
    assert_rejected_maintenance_inputs(database.client()?).await?;
    protect_publication_upload(
        database.client()?,
        REPOSITORY_ID,
        RECOVERY_ATTEMPT_ID,
        &object_key,
    )
    .await?;
    renew_publication_attempt(database.client()?, REPOSITORY_ID, RECOVERY_ATTEMPT_ID).await?;

    assert!(
        quarantine_unpublished_uploads(database.client()?, MAX_PUBLICATION_MAINTENANCE_BATCH)
            .await?
            .is_empty()
    );
    database
        .client()?
        .execute(
            "UPDATE publication_attempts \
             SET lease_expires_at = CURRENT_TIMESTAMP - INTERVAL '1 second' \
             WHERE repository_id = $1 AND id = $2",
            &[&REPOSITORY_ID, &RECOVERY_ATTEMPT_ID],
        )
        .await?;
    assert!(matches!(
        renew_publication_attempt(database.client()?, REPOSITORY_ID, RECOVERY_ATTEMPT_ID).await,
        Err(PublicationAttemptError::AttemptNotActive)
    ));
    assert_eq!(
        expire_stale_publication_attempts(database.client()?, MAX_PUBLICATION_MAINTENANCE_BATCH)
            .await?,
        1
    );
    let quarantined =
        quarantine_unpublished_uploads(database.client()?, MAX_PUBLICATION_MAINTENANCE_BATCH)
            .await?;
    assert_eq!(quarantined.len(), 1);
    assert_eq!(quarantined[0].object_key(), object_key);
    assert!(
        quarantine_unpublished_uploads(database.client()?, MAX_PUBLICATION_MAINTENANCE_BATCH)
            .await?
            .is_empty()
    );
    let state = database
        .client()?
        .query_one(
            "SELECT state, completed_at IS NOT NULL, lease_expires_at IS NULL \
             FROM publication_attempts WHERE repository_id = $1 AND id = $2",
            &[&REPOSITORY_ID, &RECOVERY_ATTEMPT_ID],
        )
        .await?;
    assert_eq!(state.try_get::<_, &str>(0)?, "failed");
    assert!(state.try_get::<_, bool>(1)?);
    assert!(state.try_get::<_, bool>(2)?);
    database.close().await
}

async fn assert_rejected_maintenance_inputs(client: &tokio_postgres::Client) -> TestResult {
    let upload_key_prefix = format!("repositories/{REPOSITORY_ID}/attempts/{RECOVERY_ATTEMPT_ID}/");
    assert!(matches!(
        protect_publication_upload(
            client,
            REPOSITORY_ID,
            RECOVERY_ATTEMPT_ID,
            &upload_key_prefix,
        )
        .await,
        Err(PublicationAttemptError::InvalidUploadKey)
    ));
    assert!(matches!(
        protect_publication_upload(
            client,
            REPOSITORY_ID,
            RECOVERY_ATTEMPT_ID,
            "repositories/other/segments/recovery",
        )
        .await,
        Err(PublicationAttemptError::InvalidUploadKey)
    ));
    assert!(matches!(
        expire_stale_publication_attempts(
            client,
            MAX_PUBLICATION_MAINTENANCE_BATCH + 1,
        )
        .await,
        Err(PublicationAttemptError::MaintenanceLimitExceeded {
            actual,
            maximum: MAX_PUBLICATION_MAINTENANCE_BATCH,
        }) if actual == MAX_PUBLICATION_MAINTENANCE_BATCH + 1
    ));
    Ok(())
}

async fn attempt_lifecycle_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    insert_test_repository(database.client()?, REPOSITORY_ID).await?;

    assert!(matches!(
        start_publication_attempt(
            database.client()?,
            MISSING_REPOSITORY_ID,
            ATTEMPT_ID,
            COMMAND_CHECKSUM,
        )
        .await,
        Err(PublicationAttemptError::RepositoryNotFound)
    ));

    let additional = database.additional_client().await?;
    let second_claim = tokio::spawn(async move {
        start_publication_attempt(&additional, REPOSITORY_ID, ATTEMPT_ID, COMMAND_CHECKSUM).await
    });
    let first = start_publication_attempt(
        database.client()?,
        REPOSITORY_ID,
        ATTEMPT_ID,
        COMMAND_CHECKSUM,
    )
    .await;
    let second = second_claim.await?;
    let attempt = match (first, second) {
        (
            Ok(PublicationAttemptStart::Started(attempt)),
            Err(PublicationAttemptError::AttemptInProgress),
        )
        | (
            Err(PublicationAttemptError::AttemptInProgress),
            Ok(PublicationAttemptStart::Started(attempt)),
        ) => attempt,
        other => return Err(format!("unexpected concurrent claim results: {other:?}").into()),
    };
    assert_eq!(attempt.repository_id(), REPOSITORY_ID);
    assert_eq!(attempt.id(), ATTEMPT_ID);
    assert_eq!(
        attempt.upload_key_prefix(),
        format!("repositories/{REPOSITORY_ID}/attempts/{ATTEMPT_ID}/")
    );
    assert_attempt_state(database.client()?, "active", false, true).await?;

    assert!(matches!(
        start_publication_attempt(database.client()?, REPOSITORY_ID, ATTEMPT_ID, [2; 32],).await,
        Err(PublicationAttemptError::AttemptConflict)
    ));

    fail_publication_attempt(database.client()?, REPOSITORY_ID, ATTEMPT_ID).await?;
    fail_publication_attempt(database.client()?, REPOSITORY_ID, ATTEMPT_ID).await?;
    assert_attempt_state(database.client()?, "failed", true, false).await?;

    assert!(matches!(
        fail_publication_attempt(database.client()?, MISSING_REPOSITORY_ID, ATTEMPT_ID).await,
        Err(PublicationAttemptError::AttemptNotActive)
    ));
    database.close().await
}

async fn assert_attempt_state(
    client: &tokio_postgres::Client,
    expected_state: &str,
    completed: bool,
    leased: bool,
) -> TestResult {
    let row = client
        .query_one(
            "SELECT state, completed_at IS NOT NULL, \
                    lease_expires_at IS NOT NULL \
                    AND lease_expires_at > CURRENT_TIMESTAMP \
             FROM publication_attempts \
             WHERE repository_id = $1 AND id = $2",
            &[&REPOSITORY_ID, &ATTEMPT_ID],
        )
        .await?;
    assert_eq!(row.try_get::<_, &str>(0)?, expected_state);
    assert_eq!(row.try_get::<_, bool>(1)?, completed);
    assert_eq!(row.try_get::<_, bool>(2)?, leased);
    Ok(())
}
