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

async fn bind_subject(
    transaction: &tokio_postgres::Transaction<'_>,
    subject: &str,
    id: Uuid,
) -> Result<(), tokio_postgres::Error> {
    transaction
        .execute(
            "INSERT INTO hydra_identities (subject, actor_id) VALUES ($1, $2)",
            &[&subject, &id],
        )
        .await?;
    Ok(())
}

async fn lock_subject(
    transaction: &tokio_postgres::Transaction<'_>,
    subject: &str,
) -> Result<Option<Uuid>, tokio_postgres::Error> {
    transaction
        .query_one(
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
            &[&subject],
        )
        .await?;
    transaction
        .query_opt(
            "SELECT actor_id FROM hydra_identities WHERE subject = $1",
            &[&subject],
        )
        .await?
        .map(|row| row.try_get(0))
        .transpose()
}

/// Returns the actor for a verified subject, provisioning a default handle on first publication.
///
/// # Errors
///
/// Returns a database error if the identity could not be read or created.
pub async fn ensure_publish_actor(
    client: &mut Client,
    subject: &str,
) -> Result<Uuid, tokio_postgres::Error> {
    let transaction = client.transaction().await?;
    if let Some(id) = lock_subject(&transaction, subject).await? {
        transaction.commit().await?;
        return Ok(id);
    }
    let id = loop {
        let id = Uuid::new_v4();
        let handle = format!("user-{}", id.simple());
        if transaction.execute(
            "INSERT INTO actors (id, kind, handle) VALUES ($1, 'human', $2) ON CONFLICT DO NOTHING",
            &[&id, &handle],
        ).await? == 1 {
            break id;
        }
    };
    bind_subject(&transaction, subject, id).await?;
    transaction.commit().await?;
    Ok(id)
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
    let existing = lock_subject(&transaction, subject).await?;
    let actor_id = if let Some(actor_id) = existing {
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
        bind_subject(&transaction, subject, actor_id).await?;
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
        && matches!(
            error
                .as_db_error()
                .and_then(tokio_postgres::error::DbError::constraint),
            Some("actors_handle_key" | "actor_repository_paths_pkey")
        )
    {
        SetActorHandleError::HandleTaken
    } else {
        SetActorHandleError::Database(error)
    }
}

/// Pins the installation's issuer and returns false if a different one is bound.
/// Concurrent first starts serialize on the singleton primary key.
///
/// # Errors
/// Returns the database error when the issuer cannot be persisted or read.
pub async fn bind_identity_issuer(
    client: &Client,
    issuer: &str,
) -> Result<bool, tokio_postgres::Error> {
    client
        .execute(
            "INSERT INTO forge_identity_issuer (issuer) VALUES ($1) ON CONFLICT DO NOTHING",
            &[&issuer],
        )
        .await?;
    client
        .query_one("SELECT issuer = $1 FROM forge_identity_issuer", &[&issuer])
        .await?
        .try_get(0)
}
