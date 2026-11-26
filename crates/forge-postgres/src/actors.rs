use forge_core::ActorHandle;
use tokio_postgres::{Client, error::SqlState};
use uuid::Uuid;

/// One durable Forge actor identity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActorRecord {
    actor_id: Uuid,
    handle: ActorHandle,
}

impl ActorRecord {
    /// Returns the durable actor identifier.
    #[must_use]
    pub const fn actor_id(&self) -> Uuid {
        self.actor_id
    }

    /// Returns the actor's canonical public handle.
    #[must_use]
    pub const fn handle(&self) -> &ActorHandle {
        &self.handle
    }
}

/// Failure to claim or update an authenticated actor handle.
#[derive(Debug, thiserror::Error)]
pub enum SetActorHandleError {
    /// Another actor already owns the requested handle.
    #[error("actor handle is already taken")]
    HandleTaken,
    /// `PostgreSQL` rejected the operation.
    #[error(transparent)]
    Database(#[from] tokio_postgres::Error),
}

/// Claims or updates the unique handle for one verified Hydra subject.
///
/// # Errors
///
/// Rejects a handle owned by another actor and reports database failures.
pub async fn set_hydra_actor_handle(
    client: &mut Client,
    subject: &str,
    handle: &ActorHandle,
) -> Result<ActorRecord, SetActorHandleError> {
    let transaction = client.transaction().await?;
    transaction
        .query_one(
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
            &[&subject],
        )
        .await?;
    let existing = transaction
        .query_opt(
            "SELECT actor_id FROM hydra_identities WHERE subject = $1",
            &[&subject],
        )
        .await?;
    let actor_id = if let Some(existing) = existing {
        let actor_id = existing.try_get(0)?;
        transaction
            .execute(
                "UPDATE actors SET handle = $2 WHERE id = $1",
                &[&actor_id, &handle.as_str()],
            )
            .await
            .map_err(map_write_error)?;
        actor_id
    } else {
        let actor_id = Uuid::new_v4();
        transaction
            .execute(
                "INSERT INTO actors (id, kind, handle) VALUES ($1, 'human', $2)",
                &[&actor_id, &handle.as_str()],
            )
            .await
            .map_err(map_write_error)?;
        transaction
            .execute(
                "INSERT INTO hydra_identities (subject, actor_id) VALUES ($1, $2)",
                &[&subject, &actor_id],
            )
            .await?;
        actor_id
    };
    transaction.commit().await?;
    Ok(ActorRecord {
        actor_id,
        handle: handle.clone(),
    })
}

fn map_write_error(error: tokio_postgres::Error) -> SetActorHandleError {
    if error.code() == Some(&SqlState::UNIQUE_VIOLATION)
        && error
            .as_db_error()
            .and_then(tokio_postgres::error::DbError::constraint)
            == Some("actors_handle_key")
    {
        SetActorHandleError::HandleTaken
    } else {
        SetActorHandleError::Database(error)
    }
}
