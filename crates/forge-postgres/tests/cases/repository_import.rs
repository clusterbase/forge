//! Resumable repository-import lifecycle integration tests.

#[path = "repository_import/finalization.rs"]
mod finalization;

use std::error::Error;

use crate::support::{TestDatabase, insert_test_repository};
use forge_core::{GitObjectId, GitObjectKind, GitRefName};
use forge_postgres::{
    ImportAttemptState, ImportRef, ImportSegment, ImportSegmentReceipt, ObjectPublication,
    PublicationAttemptError, PublicationError, PublishBatch, PublishRefOnlyBatch, PublishRefUpdate,
    PublishSegment, RepositoryImportError, StageImportRefPage, StageImportSegment,
    expire_stale_publication_attempts, fail_publication_attempt, find_repository_import,
    import_ref_page_checksum, import_segment_object_key, migrate, protect_publication_upload,
    publish_batch, publish_ref_only_batch, publish_repository_import, renew_publication_attempt,
    seal_repository_import, stage_import_ref_page, stage_import_segment, start_publication_attempt,
    start_repository_import,
};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

const REPOSITORY_ID: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0151);
const SECOND_REPOSITORY_ID: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0152);
const ACTOR_ID: Uuid = Uuid::from_u128(0x4000_0000_0000_0000_0000_0000_0000_0151);
const OTHER_ACTOR_ID: Uuid = Uuid::from_u128(0x4000_0000_0000_0000_0000_0000_0000_0152);
const ATTEMPT_ID: Uuid = Uuid::from_u128(0x2000_0000_0000_0000_0000_0000_0000_0151);
const SECOND_ATTEMPT_ID: Uuid = Uuid::from_u128(0x2000_0000_0000_0000_0000_0000_0000_0152);
const THIRD_ATTEMPT_ID: Uuid = Uuid::from_u128(0x2000_0000_0000_0000_0000_0000_0000_0153);
const FOURTH_ATTEMPT_ID: Uuid = Uuid::from_u128(0x2000_0000_0000_0000_0000_0000_0000_0154);
const SNAPSHOT_CHECKSUM: [u8; 32] = [0x51; 32];

#[test]
fn import_start_is_idempotent_actor_bound_and_resumable() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(import_start_contract())
}

#[test]
fn import_attempt_identity_cannot_move_between_repositories() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(import_identity_conflict_contract())
}

#[test]
fn import_attempts_reject_push_lifecycle_and_publication() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(import_push_isolation_contract())
}

#[test]
fn expired_imports_release_the_repository_and_sealed_attempts_are_reclaimed() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(import_expiry_recovery_contract())
}

async fn import_push_isolation_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_writer(database.client()?).await?;
    start_repository_import(
        database.client_mut()?,
        ACTOR_ID,
        REPOSITORY_ID,
        ATTEMPT_ID,
        SNAPSHOT_CHECKSUM,
    )
    .await?;
    assert!(matches!(
        start_publication_attempt(
            database.client()?,
            REPOSITORY_ID,
            ATTEMPT_ID,
            SNAPSHOT_CHECKSUM,
        )
        .await,
        Err(PublicationAttemptError::AttemptConflict)
    ));
    assert!(matches!(
        renew_publication_attempt(database.client()?, REPOSITORY_ID, ATTEMPT_ID).await,
        Err(PublicationAttemptError::AttemptNotActive)
    ));
    assert!(matches!(
        fail_publication_attempt(database.client()?, REPOSITORY_ID, ATTEMPT_ID).await,
        Err(PublicationAttemptError::AttemptNotActive)
    ));
    assert_import_rejects_push_publication(&mut database).await?;
    database.close().await
}

async fn assert_import_rejects_push_publication(database: &mut TestDatabase) -> TestResult {
    let update = PublishRefUpdate {
        ref_name: GitRefName::new("refs/heads/main".to_owned())?,
        expected_object_id: None,
        new_object_id: Some(GitObjectId::from_sha1([1; 20])),
    };
    assert!(matches!(
        publish_ref_only_batch(
            database.client_mut()?,
            &PublishRefOnlyBatch {
                repository_id: REPOSITORY_ID,
                attempt_id: ATTEMPT_ID,
                receipt_actor_id: None,
                updates: vec![update.clone()],
            },
        )
        .await,
        Err(PublicationError::AttemptNotActive)
    ));

    start_repository_import(
        database.client_mut()?,
        ACTOR_ID,
        SECOND_REPOSITORY_ID,
        SECOND_ATTEMPT_ID,
        SNAPSHOT_CHECKSUM,
    )
    .await?;
    let object_key =
        format!("repositories/{SECOND_REPOSITORY_ID}/imports/{SECOND_ATTEMPT_ID}/segments/0");
    protect_publication_upload(
        database.client()?,
        SECOND_REPOSITORY_ID,
        SECOND_ATTEMPT_ID,
        &object_key,
    )
    .await?;
    assert!(matches!(
        publish_batch(
            database.client_mut()?,
            &PublishBatch {
                repository_id: SECOND_REPOSITORY_ID,
                attempt_id: SECOND_ATTEMPT_ID,
                receipt_actor_id: None,
                updates: vec![update],
                segment: PublishSegment {
                    id: Uuid::new_v4(),
                    object_key,
                    format_version: 1,
                    byte_length: 64,
                    checksum: [0x62; 32],
                    objects: vec![ObjectPublication {
                        id: GitObjectId::from_sha1([1; 20]),
                        byte_offset: 0,
                        byte_length: 0,
                        kind: GitObjectKind::Commit,
                    }],
                },
            },
        )
        .await,
        Err(PublicationError::AttemptNotActive)
    ));
    let visible: i64 = database
        .client()?
        .query_one(
            "SELECT (SELECT COUNT(*) FROM publication_generations) \
                    + (SELECT COUNT(*) FROM repository_refs)",
            &[],
        )
        .await?
        .try_get(0)?;
    assert_eq!(visible, 0);
    Ok(())
}

async fn import_expiry_recovery_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_writer(database.client()?).await?;
    start_repository_import(
        database.client_mut()?,
        ACTOR_ID,
        REPOSITORY_ID,
        ATTEMPT_ID,
        SNAPSHOT_CHECKSUM,
    )
    .await?;
    expire_attempt(database.client()?, REPOSITORY_ID, ATTEMPT_ID, "active").await?;
    let replacement = start_repository_import(
        database.client_mut()?,
        ACTOR_ID,
        REPOSITORY_ID,
        SECOND_ATTEMPT_ID,
        [0x52; 32],
    )
    .await?;
    assert_eq!(replacement.state(), ImportAttemptState::Active);

    start_repository_import(
        database.client_mut()?,
        ACTOR_ID,
        SECOND_REPOSITORY_ID,
        THIRD_ATTEMPT_ID,
        SNAPSHOT_CHECKSUM,
    )
    .await?;
    expire_attempt(
        database.client()?,
        SECOND_REPOSITORY_ID,
        THIRD_ATTEMPT_ID,
        "sealed",
    )
    .await?;
    let replacement = start_repository_import(
        database.client_mut()?,
        ACTOR_ID,
        SECOND_REPOSITORY_ID,
        FOURTH_ATTEMPT_ID,
        [0x53; 32],
    )
    .await?;
    assert_eq!(replacement.state(), ImportAttemptState::Active);

    expire_attempt(
        database.client()?,
        REPOSITORY_ID,
        SECOND_ATTEMPT_ID,
        "sealed",
    )
    .await?;
    assert_eq!(
        expire_stale_publication_attempts(database.client()?, 1).await?,
        1
    );
    assert_eq!(
        find_repository_import(
            database.client_mut()?,
            ACTOR_ID,
            REPOSITORY_ID,
            SECOND_ATTEMPT_ID,
        )
        .await?
        .state(),
        ImportAttemptState::Failed
    );
    database.close().await
}

async fn expire_attempt(
    client: &tokio_postgres::Client,
    repository_id: Uuid,
    attempt_id: Uuid,
    state: &str,
) -> TestResult {
    let statement = match state {
        "active" => {
            "UPDATE publication_attempts \
             SET state = 'active', lease_expires_at = CURRENT_TIMESTAMP - INTERVAL '1 second' \
             WHERE repository_id = $1 AND id = $2"
        }
        "sealed" => {
            "UPDATE publication_attempts \
             SET state = 'sealed', lease_expires_at = CURRENT_TIMESTAMP - INTERVAL '1 second' \
             WHERE repository_id = $1 AND id = $2"
        }
        _ => return Err("unsupported test attempt state".into()),
    };
    client
        .execute(statement, &[&repository_id, &attempt_id])
        .await?;
    Ok(())
}

#[test]
fn accepted_import_segment_is_idempotent_resumable_and_invisible() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(import_segment_contract())
}

#[test]
fn ref_pages_are_idempotent_canonical_resumable_and_invisible() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(import_ref_page_contract())
}

#[test]
fn invalid_or_expired_import_items_never_mutate_staged_state() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(import_staging_rejection_contract())
}

async fn import_staging_rejection_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_writer(database.client()?).await?;
    start_repository_import(
        database.client_mut()?,
        ACTOR_ID,
        REPOSITORY_ID,
        ATTEMPT_ID,
        SNAPSHOT_CHECKSUM,
    )
    .await?;
    let first = segment_fixture(import_segment_object_key(REPOSITORY_ID, ATTEMPT_ID, 0));
    assert!(matches!(
        stage_first_segment(database.client_mut()?, &first).await,
        Err(RepositoryImportError::UploadNotProtected)
    ));
    protect_publication_upload(
        database.client()?,
        REPOSITORY_ID,
        ATTEMPT_ID,
        &first.object_key,
    )
    .await?;
    stage_first_segment(database.client_mut()?, &first).await?;

    let duplicate = segment_fixture(import_segment_object_key(REPOSITORY_ID, ATTEMPT_ID, 1));
    protect_publication_upload(
        database.client()?,
        REPOSITORY_ID,
        ATTEMPT_ID,
        &duplicate.object_key,
    )
    .await?;
    assert!(matches!(
        stage_import_segment(
            database.client_mut()?,
            &StageImportSegment {
                actor_id: ACTOR_ID,
                repository_id: REPOSITORY_ID,
                attempt_id: ATTEMPT_ID,
                position: 1,
                segment: &duplicate,
            },
        )
        .await,
        Err(RepositoryImportError::DuplicateObject)
    ));

    assert_invalid_ref_pages(&mut database).await?;
    database.close().await
}

async fn assert_invalid_ref_pages(database: &mut TestDatabase) -> TestResult {
    let mut refs = vec![
        ImportRef {
            name: GitRefName::new("refs/tags/v1".to_owned())?,
            object_id: GitObjectId::from_sha1([2; 20]),
        },
        ImportRef {
            name: GitRefName::new("refs/heads/main".to_owned())?,
            object_id: GitObjectId::from_sha1([1; 20]),
        },
    ];
    let command = StageImportRefPage {
        actor_id: ACTOR_ID,
        repository_id: REPOSITORY_ID,
        attempt_id: ATTEMPT_ID,
        position: 0,
        checksum: import_ref_page_checksum(&refs),
        refs: &refs,
    };
    assert!(matches!(
        stage_import_ref_page(database.client_mut()?, &command).await,
        Err(RepositoryImportError::InvalidRefPage)
    ));
    let bad_checksum = StageImportRefPage {
        checksum: [0x99; 32],
        ..command
    };
    assert!(matches!(
        stage_import_ref_page(database.client_mut()?, &bad_checksum).await,
        Err(RepositoryImportError::ChecksumMismatch)
    ));
    refs.reverse();
    database
        .client()?
        .execute(
            "UPDATE publication_attempts \
             SET lease_expires_at = CURRENT_TIMESTAMP - INTERVAL '1 second' \
             WHERE repository_id = $1 AND id = $2",
            &[&REPOSITORY_ID, &ATTEMPT_ID],
        )
        .await?;
    let expired = StageImportRefPage {
        actor_id: ACTOR_ID,
        repository_id: REPOSITORY_ID,
        attempt_id: ATTEMPT_ID,
        position: 0,
        checksum: import_ref_page_checksum(&refs),
        refs: &refs,
    };
    assert!(matches!(
        stage_import_ref_page(database.client_mut()?, &expired).await,
        Err(RepositoryImportError::AttemptNotActive)
    ));
    assert_eq!(
        find_repository_import(database.client_mut()?, ACTOR_ID, REPOSITORY_ID, ATTEMPT_ID)
            .await?
            .state(),
        ImportAttemptState::Failed
    );
    let counts = database
        .client()?
        .query_one(
            "SELECT (SELECT COUNT(*) FROM import_segments WHERE repository_id = $1), \
                    (SELECT COUNT(*) FROM import_ref_pages WHERE repository_id = $1)",
            &[&REPOSITORY_ID],
        )
        .await?;
    assert_eq!(counts.try_get::<_, i64>(0)?, 1);
    assert_eq!(counts.try_get::<_, i64>(1)?, 0);
    Ok(())
}

async fn import_ref_page_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_writer(database.client()?).await?;
    start_repository_import(
        database.client_mut()?,
        ACTOR_ID,
        REPOSITORY_ID,
        ATTEMPT_ID,
        SNAPSHOT_CHECKSUM,
    )
    .await?;
    let page_zero = vec![ImportRef {
        name: GitRefName::new("refs/heads/main".to_owned())?,
        object_id: GitObjectId::from_sha1([1; 20]),
    }];
    let page_one = vec![ImportRef {
        name: GitRefName::new("refs/tags/v1".to_owned())?,
        object_id: GitObjectId::from_sha1([2; 20]),
    }];
    let page_one_checksum = import_ref_page_checksum(&page_one);
    let second = stage_import_ref_page(
        database.client_mut()?,
        &StageImportRefPage {
            actor_id: ACTOR_ID,
            repository_id: REPOSITORY_ID,
            attempt_id: ATTEMPT_ID,
            position: 1,
            checksum: page_one_checksum,
            refs: &page_one,
        },
    )
    .await?;
    let page_zero_checksum = import_ref_page_checksum(&page_zero);
    let first = stage_import_ref_page(
        database.client_mut()?,
        &StageImportRefPage {
            actor_id: ACTOR_ID,
            repository_id: REPOSITORY_ID,
            attempt_id: ATTEMPT_ID,
            position: 0,
            checksum: page_zero_checksum,
            refs: &page_zero,
        },
    )
    .await?;
    assert_eq!(first.position(), 0);
    assert_eq!(first.checksum(), page_zero_checksum);
    assert_eq!(first.ref_count(), 1);
    assert_eq!(second.position(), 1);
    assert_eq!(
        stage_import_ref_page(
            database.client_mut()?,
            &StageImportRefPage {
                actor_id: ACTOR_ID,
                repository_id: REPOSITORY_ID,
                attempt_id: ATTEMPT_ID,
                position: 0,
                checksum: page_zero_checksum,
                refs: &page_zero,
            },
        )
        .await?,
        first
    );

    let status =
        find_repository_import(database.client_mut()?, ACTOR_ID, REPOSITORY_ID, ATTEMPT_ID).await?;
    assert_eq!(status.ref_pages(), [first, second]);
    let visible: i64 = database
        .client()?
        .query_one(
            "SELECT COUNT(*) FROM repository_refs WHERE repository_id = $1",
            &[&REPOSITORY_ID],
        )
        .await?
        .try_get(0)?;
    assert_eq!(visible, 0);

    database.close().await
}

async fn import_segment_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_writer(database.client()?).await?;
    let started = start_repository_import(
        database.client_mut()?,
        ACTOR_ID,
        REPOSITORY_ID,
        ATTEMPT_ID,
        SNAPSHOT_CHECKSUM,
    )
    .await?;
    let object_key = import_segment_object_key(REPOSITORY_ID, ATTEMPT_ID, 0);
    protect_publication_upload(database.client()?, REPOSITORY_ID, ATTEMPT_ID, &object_key).await?;
    let segment = segment_fixture(object_key);
    let accepted = stage_first_segment(database.client_mut()?, &segment).await?;
    assert_eq!(accepted.position(), 0);
    assert_eq!(accepted.checksum(), segment.checksum);
    assert_eq!(accepted.byte_length(), segment.byte_length);
    assert_eq!(accepted.object_count(), segment.objects.len());
    assert_eq!(
        stage_first_segment(database.client_mut()?, &segment).await?,
        accepted
    );

    let mut conflicting = segment.clone();
    conflicting.checksum = [0x62; 32];
    assert!(matches!(
        stage_first_segment(database.client_mut()?, &conflicting).await,
        Err(RepositoryImportError::ItemConflict)
    ));

    let resumed =
        find_repository_import(database.client_mut()?, ACTOR_ID, REPOSITORY_ID, ATTEMPT_ID).await?;
    assert_eq!(
        resumed.expires_at_unix_seconds(),
        started.expires_at_unix_seconds()
    );
    assert_eq!(resumed.segments(), [accepted]);
    assert_import_is_invisible(database.client()?).await?;

    database.close().await
}

fn segment_fixture(object_key: String) -> ImportSegment {
    ImportSegment {
        object_key,
        format_version: 1,
        byte_length: 128,
        checksum: [0x61; 32],
        objects: vec![
            ObjectPublication {
                id: GitObjectId::from_sha1([1; 20]),
                byte_offset: 16,
                byte_length: 0,
                kind: GitObjectKind::Blob,
            },
            ObjectPublication {
                id: GitObjectId::from_sha1([2; 20]),
                byte_offset: 32,
                byte_length: 64,
                kind: GitObjectKind::Commit,
            },
        ],
    }
}

async fn stage_first_segment(
    client: &mut tokio_postgres::Client,
    segment: &ImportSegment,
) -> Result<ImportSegmentReceipt, RepositoryImportError> {
    stage_import_segment(
        client,
        &StageImportSegment {
            actor_id: ACTOR_ID,
            repository_id: REPOSITORY_ID,
            attempt_id: ATTEMPT_ID,
            position: 0,
            segment,
        },
    )
    .await
}

async fn assert_import_is_invisible(client: &tokio_postgres::Client) -> TestResult {
    let visible: i64 = client
        .query_one(
            "SELECT (SELECT COUNT(*) FROM segments WHERE repository_id = $1) \
                    + (SELECT COUNT(*) FROM object_locations WHERE repository_id = $1) \
                    + (SELECT COUNT(*) FROM repository_refs WHERE repository_id = $1)",
            &[&REPOSITORY_ID],
        )
        .await?
        .try_get(0)?;
    assert_eq!(visible, 0);
    Ok(())
}

async fn import_start_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_writer(database.client()?).await?;
    let started = start_repository_import(
        database.client_mut()?,
        ACTOR_ID,
        REPOSITORY_ID,
        ATTEMPT_ID,
        SNAPSHOT_CHECKSUM,
    )
    .await?;
    assert_eq!(started.repository_id(), REPOSITORY_ID);
    assert_eq!(started.attempt_id(), ATTEMPT_ID);
    assert_eq!(started.state(), ImportAttemptState::Active);
    assert_eq!(started.snapshot_checksum(), SNAPSHOT_CHECKSUM);
    assert!(started.expires_at_unix_seconds().is_some());
    let replayed = start_repository_import(
        database.client_mut()?,
        ACTOR_ID,
        REPOSITORY_ID,
        ATTEMPT_ID,
        SNAPSHOT_CHECKSUM,
    )
    .await?;
    assert_eq!(replayed, started);
    assert_eq!(
        find_repository_import(database.client_mut()?, ACTOR_ID, REPOSITORY_ID, ATTEMPT_ID).await?,
        started
    );
    assert!(matches!(
        find_repository_import(
            database.client_mut()?,
            OTHER_ACTOR_ID,
            REPOSITORY_ID,
            ATTEMPT_ID,
        )
        .await,
        Err(RepositoryImportError::PermissionDenied)
    ));
    database.close().await
}

async fn import_identity_conflict_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_writer(database.client()?).await?;
    start_repository_import(
        database.client_mut()?,
        ACTOR_ID,
        REPOSITORY_ID,
        ATTEMPT_ID,
        SNAPSHOT_CHECKSUM,
    )
    .await?;
    assert!(matches!(
        start_repository_import(
            database.client_mut()?,
            ACTOR_ID,
            SECOND_REPOSITORY_ID,
            ATTEMPT_ID,
            SNAPSHOT_CHECKSUM,
        )
        .await,
        Err(RepositoryImportError::AttemptConflict)
    ));
    database.close().await
}

async fn seed_writer(client: &tokio_postgres::Client) -> TestResult {
    insert_test_repository(client, REPOSITORY_ID).await?;
    insert_test_repository(client, SECOND_REPOSITORY_ID).await?;
    for (actor_id, handle) in [(ACTOR_ID, "importer"), (OTHER_ACTOR_ID, "other-importer")] {
        client
            .execute(
                "INSERT INTO actors (id, kind, handle) VALUES ($1, 'human', $2)",
                &[&actor_id, &handle],
            )
            .await?;
    }
    client
        .execute(
            "INSERT INTO repository_permissions (repository_id, actor_id, permission) \
         VALUES ($1, $3, 'write'), ($1, $4, 'write'), \
                ($2, $3, 'write'), ($2, $4, 'write')",
            &[
                &REPOSITORY_ID,
                &SECOND_REPOSITORY_ID,
                &ACTOR_ID,
                &OTHER_ACTOR_ID,
            ],
        )
        .await?;
    Ok(())
}
