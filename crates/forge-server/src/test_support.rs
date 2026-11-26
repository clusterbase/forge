use tokio_postgres::Client;
use uuid::Uuid;

pub(super) async fn insert_test_repository(
    client: &Client,
    repository_id: Uuid,
) -> Result<(), tokio_postgres::Error> {
    const OWNER_ID: Uuid = Uuid::from_u128(0x9000_0000_0000_0000_0000_0000_0000_0002);
    client
        .execute(
            "INSERT INTO actors (id, kind, handle) VALUES ($1, 'service', 'test-owner') \
             ON CONFLICT (id) DO NOTHING",
            &[&OWNER_ID],
        )
        .await?;
    let name = format!("repository-{repository_id}");
    client
        .execute(
            "INSERT INTO repositories (id, object_format, owner_actor_id, name) \
             VALUES ($1, 'sha1', $2, $3)",
            &[&repository_id, &OWNER_ID, &name],
        )
        .await?;
    Ok(())
}
