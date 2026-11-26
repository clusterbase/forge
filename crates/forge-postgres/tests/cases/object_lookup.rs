// Published-object lookup integration tests.

use std::error::Error;

use crate::support::{TestDatabase, insert_test_repository};
use forge_core::{
    GitObjectId, GitObjectKind, GitRefName, MAX_EXTERNAL_GRAPH_REFERENCES, MAX_SEGMENT_BYTES,
};
use forge_postgres::{
    ObjectLookupError, ObjectPublication, PublishBatch, PublishRefUpdate, PublishSegment,
    PublishedObjectLocation, find_published_object, find_published_object_kinds,
    find_published_objects, load_published_ref_snapshot, migrate, protect_publication_upload,
    publish_batch,
};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

const REPOSITORY_ID: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0071);
const OTHER_REPOSITORY_ID: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0072);
const ATTEMPT_ID: Uuid = Uuid::from_u128(0x2000_0000_0000_0000_0000_0000_0000_0071);
const SEGMENT_ID: Uuid = Uuid::from_u128(0x3000_0000_0000_0000_0000_0000_0000_0071);
const COMMIT_ID: GitObjectId = GitObjectId::from_sha1([7; 20]);

#[test]
fn published_object_lookup_is_repository_scoped_and_complete() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(lookup_contract())
}

async fn lookup_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_publication(&mut database).await?;

    let location = find_published_object(database.client()?, REPOSITORY_ID, COMMIT_ID)
        .await?
        .ok_or("published object was not found")?;
    assert_eq!(
        location.object_key(),
        format!("repositories/{REPOSITORY_ID}/attempts/{ATTEMPT_ID}/segments/{SEGMENT_ID}")
    );
    assert_eq!(location.byte_offset(), 128);
    assert_eq!(location.byte_length(), 64);
    assert_eq!(location.segment_length(), 1_024);
    assert_eq!(location.kind(), GitObjectKind::Commit);
    let snapshot = load_published_ref_snapshot(database.client()?, REPOSITORY_ID)
        .await?
        .ok_or("repository snapshot was not found")?;
    let refs = snapshot.refs();
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].name().as_str(), "refs/heads/main");
    assert_eq!(refs[0].object_id(), COMMIT_ID);
    assert_eq!(snapshot.default_ref_name().as_str(), "refs/heads/main");
    assert_eq!(snapshot.head(), Some(&refs[0]));

    assert!(
        find_published_object(database.client()?, OTHER_REPOSITORY_ID, COMMIT_ID)
            .await?
            .is_none()
    );
    assert!(
        find_published_object(
            database.client()?,
            REPOSITORY_ID,
            GitObjectId::from_sha1([8; 20]),
        )
        .await?
        .is_none()
    );
    assert_bulk_lookup(database.client()?, &location).await?;

    database
        .client()?
        .execute(
            "UPDATE segments SET byte_length = $1 WHERE repository_id = $2 AND id = $3",
            &[
                &i64::try_from(MAX_SEGMENT_BYTES + 1)?,
                &REPOSITORY_ID,
                &SEGMENT_ID,
            ],
        )
        .await?;
    assert!(matches!(
        find_published_object(database.client()?, REPOSITORY_ID, COMMIT_ID).await,
        Err(ObjectLookupError::InvalidCatalog)
    ));

    database.close().await
}

async fn assert_bulk_lookup(
    client: &tokio_postgres::Client,
    location: &PublishedObjectLocation,
) -> TestResult {
    let requested = [COMMIT_ID, GitObjectId::from_sha1([8; 20])];
    let kinds = find_published_object_kinds(client, REPOSITORY_ID, &requested).await?;
    assert_eq!(kinds, vec![(COMMIT_ID, GitObjectKind::Commit)]);
    let locations = find_published_objects(client, REPOSITORY_ID, &requested).await?;
    assert_eq!(locations.len(), 1);
    assert_eq!(locations[0].0, COMMIT_ID);
    assert_eq!(&locations[0].1, location);
    assert!(
        find_published_objects(client, OTHER_REPOSITORY_ID, &[COMMIT_ID])
            .await?
            .is_empty()
    );
    let excessive = vec![COMMIT_ID; MAX_EXTERNAL_GRAPH_REFERENCES + 1];
    assert!(matches!(
        find_published_object_kinds(client, REPOSITORY_ID, &excessive).await,
        Err(ObjectLookupError::LookupLimitExceeded {
            actual,
            maximum: MAX_EXTERNAL_GRAPH_REFERENCES,
        }) if actual == excessive.len()
    ));
    assert!(matches!(
        find_published_objects(client, REPOSITORY_ID, &excessive).await,
        Err(ObjectLookupError::LookupLimitExceeded {
            actual,
            maximum: MAX_EXTERNAL_GRAPH_REFERENCES,
        }) if actual == excessive.len()
    ));
    Ok(())
}

async fn seed_publication(database: &mut TestDatabase) -> TestResult {
    let prefix = format!("repositories/{REPOSITORY_ID}/attempts/{ATTEMPT_ID}/");
    insert_test_repository(database.client()?, REPOSITORY_ID).await?;
    database
        .client()?
        .execute(
            "INSERT INTO publication_attempts \
             (id, repository_id, state, upload_key_prefix, command_checksum, lease_expires_at) \
             VALUES ($1, $2, 'active', $3, decode(repeat('00', 32), 'hex'), \
                     CURRENT_TIMESTAMP + INTERVAL '5 minutes')",
            &[&ATTEMPT_ID, &REPOSITORY_ID, &prefix],
        )
        .await?;
    let publication = PublishBatch {
        repository_id: REPOSITORY_ID,
        attempt_id: ATTEMPT_ID,
        receipt_actor_id: None,
        updates: vec![PublishRefUpdate {
            ref_name: GitRefName::new("refs/heads/main".to_owned())?,
            expected_object_id: None,
            new_object_id: Some(COMMIT_ID),
        }],
        segment: PublishSegment {
            id: SEGMENT_ID,
            object_key: format!("{prefix}segments/{SEGMENT_ID}"),
            format_version: 1,
            byte_length: 1_024,
            checksum: [9; 32],
            objects: vec![ObjectPublication {
                id: COMMIT_ID,
                byte_offset: 128,
                byte_length: 64,
                kind: GitObjectKind::Commit,
            }],
        },
    };
    protect_publication_upload(
        database.client()?,
        REPOSITORY_ID,
        ATTEMPT_ID,
        &publication.segment.object_key,
    )
    .await?;
    publish_batch(database.client_mut()?, &publication).await?;
    Ok(())
}
