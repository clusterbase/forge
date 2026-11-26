// Transactional publication integration tests.

use std::error::Error;

use crate::support::{TestDatabase, insert_test_repository};
use forge_core::{
    GitObjectId, GitObjectKind, GitRefName, MAX_GIT_OBJECT_BYTES, MAX_SEGMENT_BYTES,
    MAX_SEGMENT_OBJECTS,
};
use forge_postgres::{
    MAX_OBJECT_KEY_BYTES, ObjectPublication, PublicationError, PublishBatch, PublishRefOnlyBatch,
    PublishRefUpdate, PublishSegment, migrate, protect_publication_upload, publish_batch,
    publish_ref_only_batch,
};
use tokio_postgres::Client;
use uuid::Uuid;

pub(super) type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;
type InvalidCase = (&'static str, PublishBatch, ExpectedPublicationError);

#[derive(Clone, Copy)]
enum ExpectedPublicationError {
    Limit {
        field: &'static str,
        actual: u64,
        maximum: u64,
    },
    Range {
        offset: u64,
        length: u64,
        segment_length: u64,
    },
    Format {
        actual: u16,
        supported: u16,
    },
}

pub(super) const REPOSITORY_ID: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0011);
pub(super) const FIRST_ATTEMPT_ID: Uuid =
    Uuid::from_u128(0x2000_0000_0000_0000_0000_0000_0000_0011);
pub(super) const SECOND_ATTEMPT_ID: Uuid =
    Uuid::from_u128(0x2000_0000_0000_0000_0000_0000_0000_0012);
const THIRD_ATTEMPT_ID: Uuid = Uuid::from_u128(0x2000_0000_0000_0000_0000_0000_0000_0013);
pub(super) const FIRST_SEGMENT_ID: Uuid =
    Uuid::from_u128(0x3000_0000_0000_0000_0000_0000_0000_0011);
pub(super) const SECOND_SEGMENT_ID: Uuid =
    Uuid::from_u128(0x3000_0000_0000_0000_0000_0000_0000_0012);
const THIRD_SEGMENT_ID: Uuid = Uuid::from_u128(0x3000_0000_0000_0000_0000_0000_0000_0013);
pub(super) const FIRST_COMMIT: GitObjectId = GitObjectId::from_sha1([1; 20]);
pub(super) const SECOND_COMMIT: GitObjectId = GitObjectId::from_sha1([2; 20]);
const THIRD_COMMIT: GitObjectId = GitObjectId::from_sha1([3; 20]);
#[test]
fn publication_is_atomic_across_catalog_generation_and_ref() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(publication_contract())
}

#[test]
fn concurrent_publications_with_one_expected_ref_have_one_winner() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(concurrent_publication_contract())
}

#[test]
fn multi_ref_publication_moves_every_ref_or_none() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(multi_ref_publication_contract())
}

#[test]
fn publication_rejects_unbounded_or_invalid_metadata_before_mutation() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(invalid_metadata_contract())
}

#[test]
fn publication_rejects_segment_outside_attempt_prefix() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(attempt_prefix_contract())
}

#[test]
fn publication_catalogs_locations_with_one_database_statement() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(bulk_catalog_contract())
}

#[test]
fn publication_rejects_an_unprotected_segment() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(unprotected_segment_contract())
}

async fn unprotected_segment_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(database.client()?).await?;
    database
        .client()?
        .execute(
            "DELETE FROM publication_uploads WHERE repository_id = $1 AND publication_attempt_id = $2",
            &[&REPOSITORY_ID, &FIRST_ATTEMPT_ID],
        )
        .await?;
    let publication = publication(FIRST_ATTEMPT_ID, FIRST_SEGMENT_ID, None, FIRST_COMMIT)?;

    let error = publish_batch(database.client_mut()?, &publication)
        .await
        .err()
        .ok_or("unprotected segment was published")?;
    assert!(matches!(error, PublicationError::ObjectKeyNotProtected));
    assert_unpublished(database.client()?, FIRST_ATTEMPT_ID).await?;
    database.close().await
}

async fn publication_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(database.client()?).await?;

    let first = publication(FIRST_ATTEMPT_ID, FIRST_SEGMENT_ID, None, FIRST_COMMIT)?;
    let receipt = publish_batch(database.client_mut()?, &first).await?;
    assert_eq!(receipt.generation(), 1);
    assert_published(database.client()?, FIRST_COMMIT, 1, 1, 2).await?;

    seed_attempt(database.client()?, SECOND_ATTEMPT_ID, SECOND_SEGMENT_ID).await?;
    install_ref_failure(database.client()?).await?;
    let second = publication(
        SECOND_ATTEMPT_ID,
        SECOND_SEGMENT_ID,
        Some(FIRST_COMMIT),
        SECOND_COMMIT,
    )?;

    let error = publish_batch(database.client_mut()?, &second)
        .await
        .err()
        .ok_or("injected transaction failure was accepted")?;
    assert!(matches!(error, PublicationError::Database(_)));
    assert_published(database.client()?, FIRST_COMMIT, 1, 1, 2).await?;
    assert_attempt_active(database.client()?, SECOND_ATTEMPT_ID).await?;

    remove_ref_failure(database.client()?).await?;
    let receipt = publish_batch(database.client_mut()?, &second).await?;
    assert_eq!(receipt.generation(), 2);
    assert_published(database.client()?, SECOND_COMMIT, 2, 2, 3).await?;

    seed_attempt(database.client()?, THIRD_ATTEMPT_ID, THIRD_SEGMENT_ID).await?;
    install_catalog_failure(database.client()?).await?;
    let stale = publication(
        THIRD_ATTEMPT_ID,
        THIRD_SEGMENT_ID,
        Some(FIRST_COMMIT),
        THIRD_COMMIT,
    )?;
    let error = publish_batch(database.client_mut()?, &stale)
        .await
        .err()
        .ok_or("stale compare-and-swap was accepted")?;
    assert!(matches!(error, PublicationError::RefConflict));
    remove_catalog_failure(database.client()?).await?;
    assert_published(database.client()?, SECOND_COMMIT, 2, 2, 3).await?;
    assert_attempt_active(database.client()?, THIRD_ATTEMPT_ID).await?;

    database.close().await
}

async fn concurrent_publication_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(database.client()?).await?;
    let baseline = publication(FIRST_ATTEMPT_ID, FIRST_SEGMENT_ID, None, FIRST_COMMIT)?;
    publish_batch(database.client_mut()?, &baseline).await?;
    seed_attempt(database.client()?, SECOND_ATTEMPT_ID, SECOND_SEGMENT_ID).await?;
    seed_attempt(database.client()?, THIRD_ATTEMPT_ID, THIRD_SEGMENT_ID).await?;

    let mut first_client = database.additional_client().await?;
    let mut second_client = database.additional_client().await?;
    let first = publication(
        SECOND_ATTEMPT_ID,
        SECOND_SEGMENT_ID,
        Some(FIRST_COMMIT),
        SECOND_COMMIT,
    )?;
    let second = publication(
        THIRD_ATTEMPT_ID,
        THIRD_SEGMENT_ID,
        Some(FIRST_COMMIT),
        THIRD_COMMIT,
    )?;
    let first_task = tokio::spawn(async move { publish_batch(&mut first_client, &first).await });
    let second_task = tokio::spawn(async move { publish_batch(&mut second_client, &second).await });
    let first_result = first_task.await?;
    let second_result = second_task.await?;

    assert_ne!(first_result.is_ok(), second_result.is_ok());
    let (winner_id, winner_attempt, loser_attempt) = if first_result.is_ok() {
        (SECOND_COMMIT, SECOND_ATTEMPT_ID, THIRD_ATTEMPT_ID)
    } else {
        (THIRD_COMMIT, THIRD_ATTEMPT_ID, SECOND_ATTEMPT_ID)
    };
    let losing_error = if let Err(error) = first_result {
        error
    } else if let Err(error) = second_result {
        error
    } else {
        return Err("concurrent publications did not produce a loser".into());
    };
    assert!(matches!(losing_error, PublicationError::RefConflict));
    assert_published(database.client()?, winner_id, 2, 2, 3).await?;
    assert_attempt_published(database.client()?, winner_attempt).await?;
    assert_attempt_active(database.client()?, loser_attempt).await?;

    database.close().await
}

async fn multi_ref_publication_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(database.client()?).await?;
    let mut first = publication(FIRST_ATTEMPT_ID, FIRST_SEGMENT_ID, None, FIRST_COMMIT)?;
    first.updates.push(PublishRefUpdate {
        ref_name: GitRefName::new("refs/heads/mirror".to_owned())?,
        expected_object_id: None,
        new_object_id: Some(FIRST_COMMIT),
    });
    publish_batch(database.client_mut()?, &first).await?;
    assert_refs(database.client()?, FIRST_COMMIT, 1).await?;

    seed_attempt(database.client()?, SECOND_ATTEMPT_ID, SECOND_SEGMENT_ID).await?;
    let mut stale = publication(
        SECOND_ATTEMPT_ID,
        SECOND_SEGMENT_ID,
        Some(FIRST_COMMIT),
        SECOND_COMMIT,
    )?;
    stale.updates.push(PublishRefUpdate {
        ref_name: GitRefName::new("refs/heads/mirror".to_owned())?,
        expected_object_id: Some(THIRD_COMMIT),
        new_object_id: Some(SECOND_COMMIT),
    });
    let error = publish_batch(database.client_mut()?, &stale)
        .await
        .err()
        .ok_or("partially stale atomic publication succeeded")?;
    assert!(matches!(error, PublicationError::RefConflict));
    assert_refs(database.client()?, FIRST_COMMIT, 1).await?;
    assert_attempt_active(database.client()?, SECOND_ATTEMPT_ID).await?;

    stale.updates[1].expected_object_id = Some(FIRST_COMMIT);
    let receipt = publish_batch(database.client_mut()?, &stale).await?;
    assert_eq!(receipt.generation(), 2);
    assert_refs(database.client()?, SECOND_COMMIT, 2).await?;

    seed_attempt(database.client()?, THIRD_ATTEMPT_ID, THIRD_SEGMENT_ID).await?;
    let ref_only = PublishRefOnlyBatch {
        repository_id: REPOSITORY_ID,
        attempt_id: THIRD_ATTEMPT_ID,
        receipt_actor_id: None,
        updates: stale
            .updates
            .iter()
            .map(|update| PublishRefUpdate {
                ref_name: update.ref_name.clone(),
                expected_object_id: Some(SECOND_COMMIT),
                new_object_id: Some(FIRST_COMMIT),
            })
            .collect(),
    };
    let receipt = publish_ref_only_batch(database.client_mut()?, &ref_only).await?;
    assert_eq!(receipt.generation(), 3);
    assert_refs(database.client()?, FIRST_COMMIT, 3).await?;
    let segment_count = database
        .client()?
        .query_one(
            "SELECT COUNT(*) FROM segments WHERE repository_id = $1",
            &[&REPOSITORY_ID],
        )
        .await?
        .try_get::<_, i64>(0)?;
    assert_eq!(segment_count, 2);
    database.close().await
}

async fn invalid_metadata_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(database.client()?).await?;

    let mut empty = publication(FIRST_ATTEMPT_ID, FIRST_SEGMENT_ID, None, FIRST_COMMIT)?;
    empty.updates.clear();
    let error = publish_batch(database.client_mut()?, &empty)
        .await
        .err()
        .ok_or("empty ref update was accepted")?;
    assert!(matches!(
        error,
        PublicationError::RefUpdateCount { actual: 0, .. }
    ));

    let mut duplicate = publication(FIRST_ATTEMPT_ID, FIRST_SEGMENT_ID, None, FIRST_COMMIT)?;
    duplicate.updates.push(duplicate.updates[0].clone());
    let error = publish_batch(database.client_mut()?, &duplicate)
        .await
        .err()
        .ok_or("duplicate ref update was accepted")?;
    assert!(matches!(error, PublicationError::DuplicateRef));

    let mut excessive = publication(FIRST_ATTEMPT_ID, FIRST_SEGMENT_ID, None, FIRST_COMMIT)?;
    excessive.updates = (0..=forge_core::MAX_ATOMIC_REF_UPDATES)
        .map(|index| {
            Ok(PublishRefUpdate {
                ref_name: GitRefName::new(format!("refs/heads/branch-{index}"))?,
                expected_object_id: None,
                new_object_id: Some(FIRST_COMMIT),
            })
        })
        .collect::<TestResult<Vec<_>>>()?;
    let error = publish_batch(database.client_mut()?, &excessive)
        .await
        .err()
        .ok_or("excessive ref updates were accepted")?;
    assert!(matches!(
        error,
        PublicationError::RefUpdateCount {
            actual,
            maximum: forge_core::MAX_ATOMIC_REF_UPDATES
        } if actual == forge_core::MAX_ATOMIC_REF_UPDATES + 1
    ));

    let mut cases = Vec::from(invalid_range_cases()?);
    cases.extend(invalid_size_cases()?);
    cases.extend(invalid_key_cases()?);

    for (name, publication, expected) in cases {
        let error = publish_batch(database.client_mut()?, &publication)
            .await
            .err()
            .ok_or_else(|| format!("{name} was accepted"))?;
        assert_expected_publication_error(error, expected, name)?;
        assert_unpublished(database.client()?, FIRST_ATTEMPT_ID).await?;
    }

    database.close().await
}

async fn bulk_catalog_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(database.client()?).await?;
    install_catalog_statement_counter(database.client()?).await?;

    let publication = publication(FIRST_ATTEMPT_ID, FIRST_SEGMENT_ID, None, FIRST_COMMIT)?;
    publish_batch(database.client_mut()?, &publication).await?;

    let count = database
        .client()?
        .query_one("SELECT count FROM catalog_insert_statements", &[])
        .await?
        .try_get::<_, i32>(0)?;
    assert_eq!(count, 1);
    database.close().await
}

fn invalid_range_cases() -> TestResult<[InvalidCase; 2]> {
    let mut beyond_segment = publication(FIRST_ATTEMPT_ID, FIRST_SEGMENT_ID, None, FIRST_COMMIT)?;
    beyond_segment.segment.objects[0].byte_offset = beyond_segment.segment.byte_length;
    let mut overflowing_range =
        publication(FIRST_ATTEMPT_ID, FIRST_SEGMENT_ID, None, FIRST_COMMIT)?;
    overflowing_range.segment.objects[0].byte_offset = u64::MAX;
    overflowing_range.segment.objects[0].byte_length = 1;
    Ok([
        (
            "range beyond segment",
            beyond_segment,
            ExpectedPublicationError::Range {
                offset: 1_024,
                length: 64,
                segment_length: 1_024,
            },
        ),
        (
            "overflowing range",
            overflowing_range,
            ExpectedPublicationError::Range {
                offset: u64::MAX,
                length: 1,
                segment_length: 1_024,
            },
        ),
    ])
}

fn invalid_size_cases() -> TestResult<Vec<InvalidCase>> {
    let mut unrepresentable = publication(FIRST_ATTEMPT_ID, FIRST_SEGMENT_ID, None, FIRST_COMMIT)?;
    unrepresentable.segment.byte_length = u64::MAX;
    let mut oversized_segment =
        publication(FIRST_ATTEMPT_ID, FIRST_SEGMENT_ID, None, FIRST_COMMIT)?;
    oversized_segment.segment.byte_length = MAX_SEGMENT_BYTES + 1;
    let mut oversized_object = publication(FIRST_ATTEMPT_ID, FIRST_SEGMENT_ID, None, FIRST_COMMIT)?;
    oversized_object.segment.objects[0].byte_length = MAX_GIT_OBJECT_BYTES + 1;
    let mut too_many_objects = publication(FIRST_ATTEMPT_ID, FIRST_SEGMENT_ID, None, FIRST_COMMIT)?;
    too_many_objects.segment.objects = vec![
        ObjectPublication {
            id: FIRST_COMMIT,
            byte_offset: 0,
            byte_length: 0,
            kind: GitObjectKind::Blob,
        };
        MAX_SEGMENT_OBJECTS + 1
    ];
    let mut unsupported_format =
        publication(FIRST_ATTEMPT_ID, FIRST_SEGMENT_ID, None, FIRST_COMMIT)?;
    unsupported_format.segment.format_version = 2;
    Ok(vec![
        limit_case(
            "unrepresentable segment length",
            unrepresentable,
            "segment byte length",
            u64::MAX,
            MAX_SEGMENT_BYTES,
        ),
        limit_case(
            "excessive segment length",
            oversized_segment,
            "segment byte length",
            MAX_SEGMENT_BYTES + 1,
            MAX_SEGMENT_BYTES,
        ),
        limit_case(
            "excessive object length",
            oversized_object,
            "object byte length",
            MAX_GIT_OBJECT_BYTES + 1,
            MAX_GIT_OBJECT_BYTES,
        ),
        limit_case(
            "excessive object count",
            too_many_objects,
            "object count",
            u64::try_from(MAX_SEGMENT_OBJECTS + 1)?,
            u64::try_from(MAX_SEGMENT_OBJECTS)?,
        ),
        (
            "unsupported segment format",
            unsupported_format,
            ExpectedPublicationError::Format {
                actual: 2,
                supported: 1,
            },
        ),
    ])
}

fn invalid_key_cases() -> TestResult<[InvalidCase; 1]> {
    let mut long_key = publication(FIRST_ATTEMPT_ID, FIRST_SEGMENT_ID, None, FIRST_COMMIT)?;
    long_key.segment.object_key = "k".repeat(usize::try_from(MAX_OBJECT_KEY_BYTES + 1)?);
    Ok([limit_case(
        "excessive object key",
        long_key,
        "object key byte length",
        MAX_OBJECT_KEY_BYTES + 1,
        MAX_OBJECT_KEY_BYTES,
    )])
}

const fn limit_case(
    name: &'static str,
    publication: PublishBatch,
    field: &'static str,
    actual: u64,
    maximum: u64,
) -> InvalidCase {
    (
        name,
        publication,
        ExpectedPublicationError::Limit {
            field,
            actual,
            maximum,
        },
    )
}

fn assert_expected_publication_error(
    error: PublicationError,
    expected: ExpectedPublicationError,
    name: &str,
) -> TestResult {
    match (error, expected) {
        (
            PublicationError::MetadataLimitExceeded {
                field,
                actual,
                maximum,
            },
            ExpectedPublicationError::Limit {
                field: expected_field,
                actual: expected_actual,
                maximum: expected_maximum,
            },
        ) => {
            assert_eq!(field, expected_field, "{name}");
            assert_eq!(actual, expected_actual, "{name}");
            assert_eq!(maximum, expected_maximum, "{name}");
            Ok(())
        }
        (
            PublicationError::InvalidObjectRange {
                offset,
                length,
                segment_length,
            },
            ExpectedPublicationError::Range {
                offset: expected_offset,
                length: expected_length,
                segment_length: expected_segment_length,
            },
        ) => {
            assert_eq!(offset, expected_offset, "{name}");
            assert_eq!(length, expected_length, "{name}");
            assert_eq!(segment_length, expected_segment_length, "{name}");
            Ok(())
        }
        (
            PublicationError::UnsupportedSegmentFormat { actual, supported },
            ExpectedPublicationError::Format {
                actual: expected_actual,
                supported: expected_supported,
            },
        ) => {
            assert_eq!(actual, expected_actual, "{name}");
            assert_eq!(supported, expected_supported, "{name}");
            Ok(())
        }
        (unexpected, _) => Err(format!("{name} returned {unexpected:?}").into()),
    }
}

async fn attempt_prefix_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(database.client()?).await?;
    let mut outside = publication(FIRST_ATTEMPT_ID, FIRST_SEGMENT_ID, None, FIRST_COMMIT)?;
    outside.segment.object_key = format!(
        "repositories/{REPOSITORY_ID}/attempts/{SECOND_ATTEMPT_ID}/segments/{FIRST_SEGMENT_ID}"
    );

    let error = publish_batch(database.client_mut()?, &outside)
        .await
        .err()
        .ok_or("segment outside the attempt prefix was accepted")?;
    assert!(matches!(error, PublicationError::ObjectKeyOutsideAttempt));
    assert_unpublished(database.client()?, FIRST_ATTEMPT_ID).await?;

    database.close().await
}

pub(super) fn publication(
    attempt_id: Uuid,
    segment_id: Uuid,
    expected_object_id: Option<GitObjectId>,
    new_object_id: GitObjectId,
) -> TestResult<PublishBatch> {
    let mut objects = vec![ObjectPublication {
        id: new_object_id,
        byte_offset: 128,
        byte_length: 64,
        kind: GitObjectKind::Commit,
    }];
    if expected_object_id.is_none() {
        objects.push(ObjectPublication {
            id: GitObjectId::from_sha1([0; 20]),
            byte_offset: 192,
            byte_length: 0,
            kind: GitObjectKind::Blob,
        });
    }
    Ok(PublishBatch {
        repository_id: REPOSITORY_ID,
        attempt_id,
        receipt_actor_id: None,
        updates: vec![PublishRefUpdate {
            ref_name: GitRefName::new("refs/heads/main".to_owned())?,
            expected_object_id,
            new_object_id: Some(new_object_id),
        }],
        segment: PublishSegment {
            id: segment_id,
            object_key: format!(
                "repositories/{REPOSITORY_ID}/attempts/{attempt_id}/segments/{segment_id}"
            ),
            format_version: 1,
            byte_length: 1_024,
            checksum: [9; 32],
            objects,
        },
    })
}

pub(super) async fn seed_repository(client: &Client) -> TestResult {
    insert_test_repository(client, REPOSITORY_ID).await?;
    seed_attempt(client, FIRST_ATTEMPT_ID, FIRST_SEGMENT_ID).await
}

pub(super) async fn seed_attempt(
    client: &Client,
    attempt_id: Uuid,
    segment_id: Uuid,
) -> TestResult {
    client
        .execute(
            "INSERT INTO publication_attempts \
             (id, repository_id, state, upload_key_prefix, command_checksum, lease_expires_at) \
             VALUES ($1, $2, 'active', $3, decode(repeat('00', 32), 'hex'), \
                     CURRENT_TIMESTAMP + INTERVAL '5 minutes')",
            &[
                &attempt_id,
                &REPOSITORY_ID,
                &format!("repositories/{REPOSITORY_ID}/attempts/{attempt_id}/"),
            ],
        )
        .await?;
    protect_publication_upload(
        client,
        REPOSITORY_ID,
        attempt_id,
        &format!("repositories/{REPOSITORY_ID}/attempts/{attempt_id}/segments/{segment_id}"),
    )
    .await?;
    Ok(())
}

async fn assert_unpublished(client: &Client, attempt_id: Uuid) -> TestResult {
    assert_attempt_active(client, attempt_id).await?;
    let counts = client
        .query_one(
            "SELECT \
                (SELECT COUNT(*) FROM publication_generations WHERE repository_id = $1), \
                (SELECT COUNT(*) FROM segments WHERE repository_id = $1), \
                (SELECT COUNT(*) FROM object_locations WHERE repository_id = $1), \
                (SELECT COUNT(*) FROM repository_refs WHERE repository_id = $1)",
            &[&REPOSITORY_ID],
        )
        .await?;
    for column in 0..4 {
        assert_eq!(counts.try_get::<_, i64>(column)?, 0);
    }
    Ok(())
}

pub(super) async fn assert_published(
    client: &Client,
    object_id: GitObjectId,
    generation: i64,
    catalog_count: i64,
    object_count: i64,
) -> TestResult {
    let stored = client
        .query_one(
            "SELECT object_id, generation FROM repository_refs \
             WHERE repository_id = $1 AND name = 'refs/heads/main'",
            &[&REPOSITORY_ID],
        )
        .await?;
    assert_eq!(stored.try_get::<_, &[u8]>(0)?, object_id.as_bytes());
    assert_eq!(stored.try_get::<_, i64>(1)?, generation);

    let counts = client
        .query_one(
            "SELECT \
                (SELECT COUNT(*) FROM publication_generations WHERE repository_id = $1), \
                (SELECT COUNT(*) FROM segments WHERE repository_id = $1), \
                (SELECT COUNT(*) FROM object_locations WHERE repository_id = $1)",
            &[&REPOSITORY_ID],
        )
        .await?;
    assert_eq!(counts.try_get::<_, i64>(0)?, catalog_count);
    assert_eq!(counts.try_get::<_, i64>(1)?, catalog_count);
    assert_eq!(counts.try_get::<_, i64>(2)?, object_count);
    Ok(())
}

async fn assert_refs(client: &Client, expected: GitObjectId, generation: i64) -> TestResult {
    let rows = client
        .query(
            "SELECT name, object_id, generation FROM repository_refs \
             WHERE repository_id = $1 ORDER BY name",
            &[&REPOSITORY_ID],
        )
        .await?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].try_get::<_, &str>(0)?, "refs/heads/main");
    assert_eq!(rows[1].try_get::<_, &str>(0)?, "refs/heads/mirror");
    for row in rows {
        assert_eq!(row.try_get::<_, &[u8]>(1)?, expected.as_bytes());
        assert_eq!(row.try_get::<_, i64>(2)?, generation);
    }
    Ok(())
}

async fn assert_attempt_published(client: &Client, attempt_id: Uuid) -> TestResult {
    let attempt = client
        .query_one(
            "SELECT state, completed_at IS NOT NULL FROM publication_attempts WHERE id = $1",
            &[&attempt_id],
        )
        .await?;
    assert_eq!(attempt.try_get::<_, &str>(0)?, "published");
    assert!(attempt.try_get::<_, bool>(1)?);
    Ok(())
}

pub(super) async fn assert_attempt_active(client: &Client, attempt_id: Uuid) -> TestResult {
    let attempt = client
        .query_one(
            "SELECT state, completed_at IS NULL FROM publication_attempts WHERE id = $1",
            &[&attempt_id],
        )
        .await?;
    assert_eq!(attempt.try_get::<_, &str>(0)?, "active");
    assert!(attempt.try_get::<_, bool>(1)?);
    Ok(())
}

async fn install_ref_failure(client: &Client) -> TestResult {
    client
        .batch_execute(
            "CREATE FUNCTION reject_ref_update() RETURNS TRIGGER LANGUAGE plpgsql AS $$ \
             BEGIN RAISE EXCEPTION 'injected ref failure'; END $$; \
             CREATE TRIGGER reject_ref_update \
             BEFORE UPDATE ON repository_refs \
             FOR EACH ROW EXECUTE FUNCTION reject_ref_update();",
        )
        .await?;
    Ok(())
}

async fn remove_ref_failure(client: &Client) -> TestResult {
    client
        .batch_execute(
            "DROP TRIGGER reject_ref_update ON repository_refs; \
             DROP FUNCTION reject_ref_update();",
        )
        .await?;
    Ok(())
}

async fn install_catalog_failure(client: &Client) -> TestResult {
    client
        .batch_execute(
            "CREATE FUNCTION reject_catalog_insert() RETURNS TRIGGER LANGUAGE plpgsql AS $$ \
             BEGIN RAISE EXCEPTION 'catalog should not run'; END $$; \
             CREATE TRIGGER reject_catalog_insert \
             BEFORE INSERT ON object_locations \
             FOR EACH STATEMENT EXECUTE FUNCTION reject_catalog_insert();",
        )
        .await?;
    Ok(())
}

async fn remove_catalog_failure(client: &Client) -> TestResult {
    client
        .batch_execute(
            "DROP TRIGGER reject_catalog_insert ON object_locations; \
             DROP FUNCTION reject_catalog_insert();",
        )
        .await?;
    Ok(())
}

async fn install_catalog_statement_counter(client: &Client) -> TestResult {
    client
        .batch_execute(
            "CREATE TABLE catalog_insert_statements (count INTEGER NOT NULL); \
             INSERT INTO catalog_insert_statements VALUES (0); \
             CREATE FUNCTION count_catalog_insert() RETURNS TRIGGER LANGUAGE plpgsql AS $$ \
             BEGIN UPDATE catalog_insert_statements SET count = count + 1; RETURN NULL; END $$; \
             CREATE TRIGGER count_catalog_insert \
             AFTER INSERT ON object_locations \
             FOR EACH STATEMENT EXECUTE FUNCTION count_catalog_insert();",
        )
        .await?;
    Ok(())
}
