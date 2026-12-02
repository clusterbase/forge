use std::num::{NonZeroU32, NonZeroU64};

use forge_core::{ActorHandle, RepositoryAuditOperation, RepositoryAuditOutcome, RepositoryName};
use tokio_postgres::{Client, GenericClient, Row};
use uuid::Uuid;

/// One immutable repository mutation audit event.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RepositoryAuditEvent {
    sequence: u64,
    repository_id: Uuid,
    actor_id: Uuid,
    actor: ActorHandle,
    operation: RepositoryAuditOperation,
    outcome: RepositoryAuditOutcome,
    target: String,
    reason: Option<String>,
    idempotency_key: Option<Uuid>,
    created_at_unix_seconds: i64,
}

/// One stable newest-to-oldest audit page.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RepositoryAuditPage {
    events: Vec<RepositoryAuditEvent>,
    next_before: Option<NonZeroU64>,
}

pub(crate) struct AcceptedRepositoryAudit<'a> {
    pub repository_id: Uuid,
    pub actor_id: Uuid,
    pub operation: RepositoryAuditOperation,
    pub target: &'a str,
    pub idempotency_key: Option<Uuid>,
}

pub(crate) struct RejectedRepositoryAudit<'a> {
    pub actor_id: Uuid,
    pub owner: &'a ActorHandle,
    pub repository: &'a RepositoryName,
    pub operation: RepositoryAuditOperation,
    pub target: &'a str,
    pub reason: &'a str,
    pub idempotency_key: Option<Uuid>,
}

pub(crate) struct RejectedRepositoryIdAudit<'a> {
    pub repository_id: Uuid,
    pub actor_id: Uuid,
    pub operation: RepositoryAuditOperation,
    pub target: &'a str,
    pub reason: &'a str,
    pub idempotency_key: Option<Uuid>,
}

pub(crate) struct RejectedOwnedRepositoryAudit<'a> {
    pub(crate) owner_id: Uuid,
    pub actor_id: Uuid,
    pub repository: &'a RepositoryName,
    pub operation: RepositoryAuditOperation,
    pub target: &'a str,
    pub reason: &'a str,
    pub idempotency_key: Option<Uuid>,
}

impl RepositoryAuditEvent {
    /// Returns the repository-local monotonic audit sequence.
    #[must_use]
    pub const fn sequence(&self) -> u64 {
        self.sequence
    }

    /// Returns the repository identifier.
    #[must_use]
    pub const fn repository_id(&self) -> Uuid {
        self.repository_id
    }

    /// Returns the stable authenticated actor identifier.
    #[must_use]
    pub const fn actor_id(&self) -> Uuid {
        self.actor_id
    }

    /// Returns the authenticated actor handle.
    #[must_use]
    pub const fn actor(&self) -> &ActorHandle {
        &self.actor
    }

    /// Returns the attempted operation.
    #[must_use]
    pub const fn operation(&self) -> RepositoryAuditOperation {
        self.operation
    }

    /// Returns whether Forge accepted or rejected the attempt.
    #[must_use]
    pub const fn outcome(&self) -> RepositoryAuditOutcome {
        self.outcome
    }

    /// Returns the bounded mutation target description.
    #[must_use]
    pub fn target(&self) -> &str {
        &self.target
    }

    /// Returns the stable rejection reason, if rejected.
    #[must_use]
    pub fn reason(&self) -> Option<&str> {
        self.reason.as_deref()
    }

    /// Returns the mutation idempotency key when the operation defines one.
    #[must_use]
    pub const fn idempotency_key(&self) -> Option<Uuid> {
        self.idempotency_key
    }

    /// Returns event time as Unix seconds.
    #[must_use]
    pub const fn created_at_unix_seconds(&self) -> i64 {
        self.created_at_unix_seconds
    }
}

impl RepositoryAuditPage {
    /// Returns the page's newest-to-oldest events.
    #[must_use]
    pub fn events(&self) -> &[RepositoryAuditEvent] {
        &self.events
    }

    /// Returns the exclusive sequence bound for the next page.
    #[must_use]
    pub const fn next_before(&self) -> Option<NonZeroU64> {
        self.next_before
    }
}

/// Failure to list repository audit history.
#[derive(Debug, thiserror::Error)]
pub enum ListRepositoryAuditError {
    /// The actor lacks repository read access.
    #[error("repository read access is required")]
    PermissionDenied,
    /// The page cursor exceeded the durable numeric range.
    #[error("audit page token exceeds the supported range")]
    InvalidCursor,
    /// Stored audit metadata violates domain invariants.
    #[error("stored repository audit metadata is invalid")]
    InvalidStoredMetadata,
    /// `PostgreSQL` rejected the operation.
    #[error(transparent)]
    Database(#[from] tokio_postgres::Error),
}

/// Lists one bounded page of audit history for a readable repository.
///
/// # Errors
///
/// Requires repository read access and valid stored audit metadata.
pub async fn list_repository_audit_events(
    client: &Client,
    actor_id: Uuid,
    owner: &ActorHandle,
    repository: &RepositoryName,
    limit: NonZeroU32,
    before: Option<NonZeroU64>,
) -> Result<RepositoryAuditPage, ListRepositoryAuditError> {
    let before = before
        .map(|sequence| i64::try_from(sequence.get()))
        .transpose()
        .map_err(|_| ListRepositoryAuditError::InvalidCursor)?;
    let fetch_limit = i64::from(limit.get()) + 1;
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
             SELECT repository.id, event.sequence, event.actor_id, actor.handle, event.operation, \
               event.outcome, event.target, event.reason, event.idempotency_key, \
               FLOOR(EXTRACT(EPOCH FROM event.created_at))::BIGINT \
             FROM readable_repository AS repository \
             LEFT JOIN LATERAL (\
                 SELECT sequence, actor_id, operation, outcome, target, reason, \
                   idempotency_key, created_at \
                 FROM repository_audit_events \
                 WHERE repository_id = repository.id \
                   AND ($4::BIGINT IS NULL OR sequence < $4) \
                 ORDER BY sequence DESC LIMIT $5\
             ) AS event ON TRUE \
             LEFT JOIN actors AS actor ON actor.id = event.actor_id \
             ORDER BY event.sequence DESC",
            &[
                &actor_id,
                &owner.as_str(),
                &repository.as_str(),
                &before,
                &fetch_limit,
            ],
        )
        .await?;
    if rows.is_empty() {
        return Err(ListRepositoryAuditError::PermissionDenied);
    }
    let mut events = rows
        .iter()
        .filter_map(|row| match row.try_get::<_, Option<i64>>(1) {
            Ok(Some(_)) => Some(decode_event(row)),
            Ok(None) => None,
            Err(error) => Some(Err(ListRepositoryAuditError::Database(error))),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let has_more = events.len() > usize::try_from(limit.get()).unwrap_or(usize::MAX);
    if has_more {
        events.pop();
    }
    let next_before = if has_more {
        events
            .last()
            .and_then(|event| NonZeroU64::new(event.sequence))
    } else {
        None
    };
    Ok(RepositoryAuditPage {
        events,
        next_before,
    })
}

pub(crate) fn decode_event(row: &Row) -> Result<RepositoryAuditEvent, ListRepositoryAuditError> {
    let sequence = u64::try_from(row.try_get::<_, i64>(1)?)
        .ok()
        .filter(|sequence| *sequence > 0)
        .ok_or(ListRepositoryAuditError::InvalidStoredMetadata)?;
    let operation = RepositoryAuditOperation::from_persisted(row.try_get(4)?)
        .ok_or(ListRepositoryAuditError::InvalidStoredMetadata)?;
    let outcome = RepositoryAuditOutcome::from_persisted(row.try_get(5)?)
        .ok_or(ListRepositoryAuditError::InvalidStoredMetadata)?;
    let reason: Option<String> = row.try_get(7)?;
    if matches!(outcome, RepositoryAuditOutcome::Accepted) != reason.is_none() {
        return Err(ListRepositoryAuditError::InvalidStoredMetadata);
    }
    Ok(RepositoryAuditEvent {
        repository_id: row.try_get(0)?,
        sequence,
        actor_id: row.try_get(2)?,
        actor: ActorHandle::new(row.try_get(3)?)
            .map_err(|_| ListRepositoryAuditError::InvalidStoredMetadata)?,
        operation,
        outcome,
        target: row.try_get(6)?,
        reason,
        idempotency_key: row.try_get(8)?,
        created_at_unix_seconds: row.try_get(9)?,
    })
}

pub(crate) async fn record_accepted_audit_event(
    database: &(impl GenericClient + Sync),
    event: &AcceptedRepositoryAudit<'_>,
) -> Result<(), tokio_postgres::Error> {
    database
        .execute(
            "INSERT INTO repository_audit_events \
             (repository_id, actor_id, operation, outcome, target, idempotency_key) \
             VALUES ($1, $2, $3, 'accepted', $4, $5)",
            &[
                &event.repository_id,
                &event.actor_id,
                &event.operation.as_str(),
                &event.target,
                &event.idempotency_key,
            ],
        )
        .await?;
    Ok(())
}

pub(crate) async fn record_rejected_audit_event(
    client: &Client,
    event: &RejectedRepositoryAudit<'_>,
) -> Result<(), tokio_postgres::Error> {
    client
        .execute(
            "INSERT INTO repository_audit_events \
             (repository_id, actor_id, operation, outcome, target, reason, idempotency_key) \
             SELECT repository.id, $1, $2, 'rejected', $3, $4, $5 \
             FROM repositories AS repository \
             JOIN actor_repository_paths AS owner ON owner.id = repository.owner_actor_id \
             WHERE owner.handle = $6 AND repository.name = $7",
            &[
                &event.actor_id,
                &event.operation.as_str(),
                &event.target,
                &event.reason,
                &event.idempotency_key,
                &event.owner.as_str(),
                &event.repository.as_str(),
            ],
        )
        .await?;
    Ok(())
}

pub(crate) async fn record_rejected_audit_event_by_id(
    database: &(impl GenericClient + Sync),
    event: &RejectedRepositoryIdAudit<'_>,
) -> Result<(), tokio_postgres::Error> {
    database
        .execute(
            "INSERT INTO repository_audit_events \
             (repository_id, actor_id, operation, outcome, target, reason, idempotency_key) \
             SELECT repository.id, actor.id, $3, 'rejected', $4, $5, $6 \
             FROM repositories AS repository CROSS JOIN actors AS actor \
             WHERE repository.id = $1 AND actor.id = $2",
            &[
                &event.repository_id,
                &event.actor_id,
                &event.operation.as_str(),
                &event.target,
                &event.reason,
                &event.idempotency_key,
            ],
        )
        .await?;
    Ok(())
}

pub(crate) async fn record_rejected_owned_repository_event(
    client: &Client,
    event: &RejectedOwnedRepositoryAudit<'_>,
) -> Result<(), tokio_postgres::Error> {
    client
        .execute(
            "INSERT INTO repository_audit_events \
             (repository_id, actor_id, operation, outcome, target, reason, idempotency_key) \
             SELECT id, $1, $2, 'rejected', $3, $4, $5 FROM repositories \
             WHERE owner_actor_id = $7 AND name = $6",
            &[
                &event.actor_id,
                &event.operation.as_str(),
                &event.target,
                &event.reason,
                &event.idempotency_key,
                &event.repository.as_str(),
                &event.owner_id,
            ],
        )
        .await?;
    Ok(())
}
