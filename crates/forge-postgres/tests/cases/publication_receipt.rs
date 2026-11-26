//! Durable authenticated publication-receipt integration tests.

use crate::support::{TestDatabase, insert_test_repository};
use forge_core::{GitObjectId, GitObjectKind, GitRefName};
use forge_postgres::{
    ObjectPublication, PublishBatch, PublishRefUpdate, PublishSegment, migrate,
    protect_publication_upload, publish_batch,
};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const REPOSITORY_ID: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0015);
const ATTEMPT_ID: Uuid = Uuid::from_u128(0x2000_0000_0000_0000_0000_0000_0000_0015);
const SEGMENT_ID: Uuid = Uuid::from_u128(0x3000_0000_0000_0000_0000_0000_0000_0015);
const ACTOR_ID: Uuid = Uuid::from_u128(0x4000_0000_0000_0000_0000_0000_0000_0015);
const COMMIT_ID: GitObjectId = GitObjectId::from_sha1([15; 20]);

#[test]
fn accepted_publication_records_one_authenticated_receipt() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(receipt_contract())
}

async fn receipt_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed(database.client()?).await?;
    let updates = vec![
        PublishRefUpdate {
            ref_name: GitRefName::new("refs/heads/main".to_owned())?,
            expected_object_id: None,
            new_object_id: Some(COMMIT_ID),
        },
        PublishRefUpdate {
            ref_name: GitRefName::new("refs/tags/v1".to_owned())?,
            expected_object_id: None,
            new_object_id: Some(COMMIT_ID),
        },
    ];
    let publication = PublishBatch {
        repository_id: REPOSITORY_ID,
        attempt_id: ATTEMPT_ID,
        receipt_actor_id: Some(ACTOR_ID),
        updates,
        segment: PublishSegment {
            id: SEGMENT_ID,
            object_key: object_key(),
            format_version: 1,
            byte_length: 256,
            checksum: [15; 32],
            objects: vec![ObjectPublication {
                id: COMMIT_ID,
                byte_offset: 64,
                byte_length: 64,
                kind: GitObjectKind::Commit,
            }],
        },
    };

    let committed = publish_batch(database.client_mut()?, &publication).await?;
    assert_eq!(committed.generation(), 1);
    let receipt = database
        .client()?
        .query_one(
            "SELECT generation, actor_id, published_at <= CURRENT_TIMESTAMP \
             FROM publication_receipts \
             WHERE repository_id = $1 AND publication_attempt_id = $2",
            &[&REPOSITORY_ID, &ATTEMPT_ID],
        )
        .await?;
    assert_eq!(receipt.try_get::<_, i64>(0)?, 1);
    assert_eq!(receipt.try_get::<_, Uuid>(1)?, ACTOR_ID);
    assert!(receipt.try_get::<_, bool>(2)?);
    let refs = database
        .client()?
        .query(
            "SELECT name, previous_object_id, new_object_id \
             FROM publication_receipt_refs \
             WHERE repository_id = $1 AND publication_attempt_id = $2 ORDER BY name",
            &[&REPOSITORY_ID, &ATTEMPT_ID],
        )
        .await?;
    assert_eq!(refs.len(), 2);
    assert_eq!(refs[0].try_get::<_, &str>(0)?, "refs/heads/main");
    assert_eq!(refs[1].try_get::<_, &str>(0)?, "refs/tags/v1");
    for result in refs {
        assert_eq!(result.try_get::<_, Option<&[u8]>>(1)?, None);
        assert_eq!(result.try_get::<_, &[u8]>(2)?, COMMIT_ID.as_bytes());
    }
    database.close().await
}

async fn seed(client: &tokio_postgres::Client) -> TestResult {
    insert_test_repository(client, REPOSITORY_ID).await?;
    client
        .execute(
            "INSERT INTO actors (id, kind, handle) VALUES ($1, 'service', 'receipt-test')",
            &[&ACTOR_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO publication_attempts \
             (id, repository_id, state, upload_key_prefix, command_checksum, lease_expires_at) \
             VALUES ($1, $2, 'active', $3, decode(repeat('15', 32), 'hex'), \
                     CURRENT_TIMESTAMP + INTERVAL '5 minutes')",
            &[&ATTEMPT_ID, &REPOSITORY_ID, &attempt_prefix()],
        )
        .await?;
    protect_publication_upload(client, REPOSITORY_ID, ATTEMPT_ID, &object_key()).await?;
    Ok(())
}

fn attempt_prefix() -> String {
    format!("repositories/{REPOSITORY_ID}/attempts/{ATTEMPT_ID}/")
}

fn object_key() -> String {
    format!("{}segments/{SEGMENT_ID}", attempt_prefix())
}
