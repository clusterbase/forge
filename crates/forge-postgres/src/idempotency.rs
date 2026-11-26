use tokio_postgres::{Error, Transaction};
use uuid::Uuid;

pub(crate) async fn lock_actor_key(
    transaction: &Transaction<'_>,
    actor_id: Uuid,
    idempotency_key: Uuid,
) -> Result<(), Error> {
    transaction
        .query_one(
            "SELECT pg_advisory_xact_lock(\
             hashtextextended($1::UUID::TEXT || ':' || $2::UUID::TEXT, 0))",
            &[&actor_id, &idempotency_key],
        )
        .await?;
    Ok(())
}
