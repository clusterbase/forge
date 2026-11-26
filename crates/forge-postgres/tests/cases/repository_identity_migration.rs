//! Repository identity upgrade-path coverage.

use std::error::Error;

use crate::support::TestDatabase;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

const BEFORE_IDENTITY: &[&str] = &[
    include_str!("../../migrations/0001_publication_state.sql"),
    include_str!("../../migrations/0002_empty_object_locations.sql"),
    include_str!("../../migrations/0003_publication_leases.sql"),
    include_str!("../../migrations/0004_repository_access.sql"),
    include_str!("../../migrations/0005_repository_default_ref.sql"),
    include_str!("../../migrations/0006_repository_creation_requests.sql"),
    include_str!("../../migrations/0007_hydra_identities.sql"),
    include_str!("../../migrations/0008_atomic_ref_updates.sql"),
    include_str!("../../migrations/0009_publication_receipts.sql"),
];
const IDENTITY_MIGRATION: &str = include_str!("../../migrations/0010_repository_identity.sql");
const FIXED_ID: Uuid = Uuid::from_u128(0x9000_0000_0000_0000_0000_0000_0000_0010);
const SYSTEM_ID: Uuid = Uuid::from_u128(0x4000_0000_0000_0000_0000_0000_0000_0010);
const CREATOR_ID: Uuid = Uuid::from_u128(0x4000_0000_0000_0000_0000_0000_0000_0011);
const WRITER_ID: Uuid = Uuid::from_u128(0x4000_0000_0000_0000_0000_0000_0000_0012);
const READER_ID: Uuid = Uuid::from_u128(0x4000_0000_0000_0000_0000_0000_0000_0013);
const CREATED_REPOSITORY: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0010);
const PERMISSION_REPOSITORY: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0011);
const ORPHAN_REPOSITORY: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0012);

#[test]
fn repository_identity_upgrade_preserves_actor_collisions_and_backfills_owners() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(upgrade_contract())
}

#[test]
fn repository_identity_upgrade_does_not_repurpose_a_human_system_handle() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(human_handle_collision_contract())
}

async fn upgrade_contract() -> TestResult {
    let database = TestDatabase::start(BEFORE_IDENTITY).await?;
    seed_pre_identity_state(database.client()?).await?;

    database.client()?.batch_execute(IDENTITY_MIGRATION).await?;

    let fixed = database
        .client()?
        .query_one(
            "SELECT kind, handle FROM actors WHERE id = $1",
            &[&FIXED_ID],
        )
        .await?;
    assert_eq!(fixed.try_get::<_, &str>(0)?, "human");
    assert_eq!(fixed.try_get::<_, &str>(1)?, "real-actor");
    assert_repository_owner(database.client()?, CREATED_REPOSITORY, CREATOR_ID).await?;
    assert_repository_owner(database.client()?, PERMISSION_REPOSITORY, WRITER_ID).await?;
    assert_repository_owner(database.client()?, ORPHAN_REPOSITORY, SYSTEM_ID).await?;
    let request_name: String = database
        .client()?
        .query_one(
            "SELECT repository_name FROM repository_creation_requests \
             WHERE repository_id = $1",
            &[&CREATED_REPOSITORY],
        )
        .await?
        .try_get(0)?;
    assert_eq!(request_name, format!("repository-{CREATED_REPOSITORY}"));

    database.close().await
}

async fn human_handle_collision_contract() -> TestResult {
    let database = TestDatabase::start(BEFORE_IDENTITY).await?;
    let client = database.client()?;
    client
        .execute(
            "INSERT INTO actors (id, kind, handle) VALUES \
             ($1, 'human', 'real-actor'), ($2, 'human', 'forge-system')",
            &[&FIXED_ID, &SYSTEM_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO repositories (id, object_format) VALUES ($1, 'sha1')",
            &[&ORPHAN_REPOSITORY],
        )
        .await?;

    client.batch_execute(IDENTITY_MIGRATION).await?;

    let human = client
        .query_one("SELECT kind FROM actors WHERE id = $1", &[&SYSTEM_ID])
        .await?;
    assert_eq!(human.try_get::<_, &str>(0)?, "human");
    let owner = client
        .query_one(
            "SELECT actor.kind, actor.handle \
             FROM repositories AS repository \
             JOIN actors AS actor ON actor.id = repository.owner_actor_id \
             WHERE repository.id = $1",
            &[&ORPHAN_REPOSITORY],
        )
        .await?;
    assert_eq!(owner.try_get::<_, &str>(0)?, "service");
    assert!(owner.try_get::<_, &str>(1)?.starts_with("forge-system-"));

    database.close().await
}

async fn assert_repository_owner(
    client: &tokio_postgres::Client,
    repository_id: Uuid,
    expected_owner: Uuid,
) -> TestResult {
    let row = client
        .query_one(
            "SELECT owner_actor_id, name FROM repositories WHERE id = $1",
            &[&repository_id],
        )
        .await?;
    assert_eq!(row.try_get::<_, Uuid>(0)?, expected_owner);
    assert_eq!(
        row.try_get::<_, &str>(1)?,
        format!("repository-{repository_id}")
    );
    Ok(())
}

async fn seed_pre_identity_state(client: &tokio_postgres::Client) -> TestResult {
    client
        .execute(
            "INSERT INTO actors (id, kind, handle) VALUES \
             ($1, 'human', 'real-actor'), \
             ($2, 'service', 'forge-system'), \
             ($3, 'human', 'creator'), \
             ($4, 'service', 'writer'), \
             ($5, 'human', 'reader')",
            &[&FIXED_ID, &SYSTEM_ID, &CREATOR_ID, &WRITER_ID, &READER_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO repositories (id, object_format) VALUES \
             ($1, 'sha1'), ($2, 'sha1'), ($3, 'sha1')",
            &[
                &CREATED_REPOSITORY,
                &PERMISSION_REPOSITORY,
                &ORPHAN_REPOSITORY,
            ],
        )
        .await?;
    client
        .execute(
            "INSERT INTO repository_creation_requests \
             (actor_id, idempotency_key, repository_id, default_ref_name) \
             VALUES ($1, $2, $3, 'refs/heads/main')",
            &[&CREATOR_ID, &Uuid::new_v4(), &CREATED_REPOSITORY],
        )
        .await?;
    client
        .execute(
            "INSERT INTO repository_permissions (repository_id, actor_id, permission) VALUES \
             ($1, $2, 'read'), ($1, $3, 'write')",
            &[&PERMISSION_REPOSITORY, &READER_ID, &WRITER_ID],
        )
        .await?;
    Ok(())
}
