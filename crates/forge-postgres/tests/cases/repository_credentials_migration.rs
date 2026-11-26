//! Repository credential migration coverage.

use std::error::Error;

use crate::support::TestDatabase;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

const BEFORE_REPOSITORY_CREDENTIALS: &[&str] = &[
    include_str!("../../migrations/0001_publication_state.sql"),
    include_str!("../../migrations/0002_empty_object_locations.sql"),
    include_str!("../../migrations/0003_publication_leases.sql"),
    include_str!("../../migrations/0004_repository_access.sql"),
    include_str!("../../migrations/0005_repository_default_ref.sql"),
    include_str!("../../migrations/0006_repository_creation_requests.sql"),
    include_str!("../../migrations/0007_hydra_identities.sql"),
    include_str!("../../migrations/0008_atomic_ref_updates.sql"),
    include_str!("../../migrations/0009_publication_receipts.sql"),
    include_str!("../../migrations/0010_repository_identity.sql"),
];
const CREDENTIAL_MIGRATION: &str = include_str!("../../migrations/0011_repository_credentials.sql");
const ACTOR_ID: Uuid = Uuid::from_u128(0x4000_0000_0000_0000_0000_0000_0000_0014);
const REPOSITORY_ID: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0014);

#[test]
fn repository_credential_upgrade_discards_unscoped_tokens_and_rejects_invalid_handles() -> TestResult
{
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(upgrade_contract())
}

async fn upgrade_contract() -> TestResult {
    let database = TestDatabase::start(BEFORE_REPOSITORY_CREDENTIALS).await?;
    let client = database.client()?;
    client
        .execute(
            "INSERT INTO actors (id, kind, handle) VALUES ($1, 'human', 'owner')",
            &[&ACTOR_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO repositories (id, object_format, owner_actor_id, name) \
             VALUES ($1, 'sha1', $2, 'project')",
            &[&REPOSITORY_ID, &ACTOR_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO repository_permissions (repository_id, actor_id, permission) \
             VALUES ($1, $2, 'write')",
            &[&REPOSITORY_ID, &ACTOR_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO credentials (id, actor_id, token_digest, expires_at) \
             VALUES ($1, $2, $3, CURRENT_TIMESTAMP + INTERVAL '5 minutes')",
            &[&Uuid::new_v4(), &ACTOR_ID, &&[7_u8; 32][..]],
        )
        .await?;

    client.batch_execute(CREDENTIAL_MIGRATION).await?;

    let credential_count: i64 = client
        .query_one("SELECT COUNT(*) FROM credentials", &[])
        .await?
        .try_get(0)?;
    assert_eq!(credential_count, 0);
    let invalid_actor = client
        .execute(
            "INSERT INTO actors (id, kind, handle) VALUES ($1, 'human', 'team/backend')",
            &[&Uuid::new_v4()],
        )
        .await;
    assert!(invalid_actor.is_err());

    database.close().await
}
