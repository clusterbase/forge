use std::num::NonZeroU32;

use forge_core::{ActorHandle, RepositoryName};
use tokio_postgres::Client;
use uuid::Uuid;

use crate::{ListRepositoryAuditError, RepositoryAuditEvent, audit_history::decode_event};

/// Maximum events returned by one durable replay query.
pub const MAX_REPOSITORY_EVENT_BATCH: u32 = 100;

/// One bounded durable repository event replay request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RepositoryEventQuery {
    /// Exclusive durable sequence from which replay begins.
    pub after: u64,
    /// Inclusive stable checkpoint, or the current checkpoint when absent.
    pub through: Option<u64>,
    /// Maximum events returned by this query.
    pub limit: NonZeroU32,
}

/// One bounded oldest-to-newest repository event replay batch.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RepositoryEventBatch {
    repository_id: Uuid,
    events: Vec<RepositoryAuditEvent>,
    high_water: u64,
}

impl RepositoryEventBatch {
    /// Returns the authorized repository identifier.
    #[must_use]
    pub const fn repository_id(&self) -> Uuid {
        self.repository_id
    }

    /// Returns durable events in oldest-to-newest order.
    #[must_use]
    pub fn events(&self) -> &[RepositoryAuditEvent] {
        &self.events
    }

    /// Returns the repository high-water sequence observed by this query.
    #[must_use]
    pub const fn high_water(&self) -> u64 {
        self.high_water
    }

    /// Returns the sequence after which the next replay must continue.
    #[must_use]
    pub fn resume_after(&self) -> u64 {
        self.events
            .last()
            .map_or(self.high_water, RepositoryAuditEvent::sequence)
    }

    /// Returns whether this batch reached its stable high-water checkpoint.
    #[must_use]
    pub fn is_caught_up(&self) -> bool {
        self.resume_after() == self.high_water
    }
}

/// Failure to replay repository events.
#[derive(Debug, thiserror::Error)]
pub enum ReadRepositoryEventsError {
    /// The actor lacks repository read access.
    #[error("repository read access is required")]
    PermissionDenied,
    /// The replay position exceeded the repository checkpoint or durable range.
    #[error("repository event cursor is invalid")]
    InvalidCursor,
    /// The requested batch exceeded the persistence-layer resource bound.
    #[error("repository event batch exceeds maximum {maximum}")]
    LimitExceeded {
        /// Largest accepted batch size.
        maximum: u32,
    },
    /// Stored event metadata violates domain invariants.
    #[error("stored repository event metadata is invalid")]
    InvalidStoredMetadata,
    /// `PostgreSQL` rejected the operation.
    #[error(transparent)]
    Database(#[from] tokio_postgres::Error),
}

/// Reads one stable oldest-to-newest batch after a durable sequence.
///
/// A missing `through` captures the repository's current high-water sequence.
/// Continuations pass that returned checkpoint back to prevent the replay from
/// expanding while new events arrive.
///
/// # Errors
///
/// Requires repository read access, a valid prior sequence, and valid stored metadata.
pub async fn read_repository_events(
    client: &Client,
    actor_id: Uuid,
    owner: &ActorHandle,
    repository: &RepositoryName,
    query: RepositoryEventQuery,
) -> Result<RepositoryEventBatch, ReadRepositoryEventsError> {
    if query.limit.get() > MAX_REPOSITORY_EVENT_BATCH {
        return Err(ReadRepositoryEventsError::LimitExceeded {
            maximum: MAX_REPOSITORY_EVENT_BATCH,
        });
    }
    let after = i64::try_from(query.after).map_err(|_| ReadRepositoryEventsError::InvalidCursor)?;
    let through = query
        .through
        .map(i64::try_from)
        .transpose()
        .map_err(|_| ReadRepositoryEventsError::InvalidCursor)?;
    let rows = client
        .query(
            "WITH readable_repository AS (\
                 SELECT repository.id FROM repositories AS repository \
                 JOIN actor_repository_paths AS owner ON owner.id = repository.owner_actor_id \
                 JOIN repository_permissions AS permission \
                   ON permission.repository_id = repository.id AND permission.actor_id = $1 \
                 WHERE owner.handle = $2 AND repository.name = $3 \
                   AND permission.permission IN ('read', 'write')\
             ) \
             SELECT repository.id, event.sequence, event.actor_id, actor.handle, \
               event.operation, event.outcome, event.target, event.reason, \
               event.idempotency_key, FLOOR(EXTRACT(EPOCH FROM event.created_at))::BIGINT, \
               COALESCE($5, high_water.sequence), high_water.sequence \
             FROM readable_repository AS repository \
             LEFT JOIN LATERAL (\
                 SELECT COALESCE(MAX(sequence), 0)::BIGINT AS sequence \
                 FROM repository_audit_events WHERE repository_id = repository.id\
             ) AS high_water ON TRUE \
             LEFT JOIN LATERAL (\
                 SELECT sequence, actor_id, operation, outcome, target, reason, \
                   idempotency_key, created_at \
                 FROM repository_audit_events \
                 WHERE repository_id = repository.id AND sequence > $4 \
                   AND sequence <= COALESCE($5, high_water.sequence) \
                 ORDER BY sequence LIMIT $6\
             ) AS event ON TRUE \
             LEFT JOIN actors AS actor ON actor.id = event.actor_id \
             ORDER BY event.sequence",
            &[
                &actor_id,
                &owner.as_str(),
                &repository.as_str(),
                &after,
                &through,
                &i64::from(query.limit.get()),
            ],
        )
        .await?;
    let Some(first) = rows.first() else {
        return Err(ReadRepositoryEventsError::PermissionDenied);
    };
    let high_water = u64::try_from(first.try_get::<_, i64>(10)?)
        .map_err(|_| ReadRepositoryEventsError::InvalidStoredMetadata)?;
    let selected_high_water = first.try_get::<_, i64>(10)?;
    let current_high_water = first.try_get::<_, i64>(11)?;
    if after > selected_high_water || selected_high_water > current_high_water {
        return Err(ReadRepositoryEventsError::InvalidCursor);
    }
    let repository_id = first.try_get(0)?;
    let events = rows
        .iter()
        .filter_map(|row| match row.try_get::<_, Option<i64>>(1) {
            Ok(Some(_)) => Some(decode_event(row).map_err(map_decode_error)),
            Ok(None) => None,
            Err(error) => Some(Err(ReadRepositoryEventsError::Database(error))),
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(RepositoryEventBatch {
        repository_id,
        events,
        high_water,
    })
}

fn map_decode_error(error: ListRepositoryAuditError) -> ReadRepositoryEventsError {
    match error {
        ListRepositoryAuditError::Database(error) => ReadRepositoryEventsError::Database(error),
        ListRepositoryAuditError::InvalidStoredMetadata
        | ListRepositoryAuditError::PermissionDenied
        | ListRepositoryAuditError::InvalidCursor => {
            ReadRepositoryEventsError::InvalidStoredMetadata
        }
    }
}
