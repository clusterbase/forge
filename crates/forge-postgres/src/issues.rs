use std::num::{NonZeroU32, NonZeroU64};

use forge_core::{ActorHandle, CollaborationContent, IssueState, RepositoryName};
use tokio_postgres::{Client, Row, Transaction};
use uuid::Uuid;

use crate::audit_history::{
    AcceptedRepositoryAudit, RejectedRepositoryAudit, record_accepted_audit_event,
    record_rejected_audit_event,
};

/// One durable repository issue.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IssueRecord {
    issue_id: Uuid,
    repository_id: Uuid,
    number: u64,
    author: ActorHandle,
    content: CollaborationContent,
    state: IssueState,
    created_at_unix_seconds: i64,
}

/// Lightweight metadata for one repository issue.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IssueSummaryRecord {
    issue_id: Uuid,
    repository_id: Uuid,
    number: u64,
    author: ActorHandle,
    title: String,
    state: IssueState,
    created_at_unix_seconds: i64,
}

impl IssueSummaryRecord {
    /// Returns the durable identifier.
    #[must_use]
    pub const fn issue_id(&self) -> Uuid {
        self.issue_id
    }
    /// Returns the repository identifier.
    #[must_use]
    pub const fn repository_id(&self) -> Uuid {
        self.repository_id
    }
    /// Returns the repository-local number.
    #[must_use]
    pub const fn number(&self) -> u64 {
        self.number
    }
    /// Returns the author handle.
    #[must_use]
    pub const fn author(&self) -> &ActorHandle {
        &self.author
    }
    /// Returns the title.
    #[must_use]
    pub fn title(&self) -> &str {
        &self.title
    }
    /// Returns the current lifecycle state.
    #[must_use]
    pub const fn state(&self) -> IssueState {
        self.state
    }
    /// Returns creation time as Unix seconds.
    #[must_use]
    pub const fn created_at_unix_seconds(&self) -> i64 {
        self.created_at_unix_seconds
    }
}

impl IssueRecord {
    /// Returns the durable identifier.
    #[must_use]
    pub const fn issue_id(&self) -> Uuid {
        self.issue_id
    }
    /// Returns the repository identifier.
    #[must_use]
    pub const fn repository_id(&self) -> Uuid {
        self.repository_id
    }
    /// Returns the repository-local number.
    #[must_use]
    pub const fn number(&self) -> u64 {
        self.number
    }
    /// Returns the author handle.
    #[must_use]
    pub const fn author(&self) -> &ActorHandle {
        &self.author
    }
    /// Returns the validated content.
    #[must_use]
    pub const fn content(&self) -> &CollaborationContent {
        &self.content
    }
    /// Returns the current lifecycle state.
    #[must_use]
    pub const fn state(&self) -> IssueState {
        self.state
    }
    /// Returns creation time as Unix seconds.
    #[must_use]
    pub const fn created_at_unix_seconds(&self) -> i64 {
        self.created_at_unix_seconds
    }
}

/// Failure to create an issue.
#[derive(Debug, thiserror::Error)]
pub enum CreateIssueError {
    /// The actor lacks write access.
    #[error("repository write access is required")]
    PermissionDenied,
    /// The key was reused with different input.
    #[error("idempotency key was already used with different input")]
    IdempotencyConflict,
    /// Stored data violates domain invariants.
    #[error("stored issue metadata is invalid")]
    InvalidStoredMetadata,
    /// `PostgreSQL` rejected the operation.
    #[error(transparent)]
    Database(#[from] tokio_postgres::Error),
}

/// Failure to list repository issues.
#[derive(Debug, thiserror::Error)]
pub enum ListIssuesError {
    /// The actor lacks repository read access.
    #[error("repository read access is required")]
    PermissionDenied,
    /// Stored data violates domain invariants.
    #[error("stored issue metadata is invalid")]
    InvalidStoredMetadata,
    /// `PostgreSQL` rejected the operation.
    #[error(transparent)]
    Database(#[from] tokio_postgres::Error),
}

/// Failure to find one repository issue.
#[derive(Debug, thiserror::Error)]
pub enum FindIssueError {
    /// The issue does not exist or the actor cannot read its repository.
    #[error("issue not found")]
    NotFound,
    /// The number cannot be represented by the durable schema.
    #[error("issue number exceeds the supported range")]
    InvalidNumber,
    /// Stored data violates domain invariants.
    #[error("stored issue metadata is invalid")]
    InvalidStoredMetadata,
    /// `PostgreSQL` rejected the operation.
    #[error(transparent)]
    Database(#[from] tokio_postgres::Error),
}

/// Finds one issue in a repository the actor can read.
///
/// # Errors
///
/// Hides missing and unreadable repositories behind the same not-found result.
pub async fn find_issue(
    client: &Client,
    actor_id: Uuid,
    owner: &ActorHandle,
    repository: &RepositoryName,
    number: NonZeroU64,
) -> Result<IssueRecord, FindIssueError> {
    let number = i64::try_from(number.get()).map_err(|_| FindIssueError::InvalidNumber)?;
    let row = client
        .query_opt(
            "SELECT issue.id, issue.repository_id, issue.number, author.handle,
             issue.title, issue.body, issue.state,
             FLOOR(EXTRACT(EPOCH FROM issue.created_at))::BIGINT
             FROM repositories AS repository
             JOIN actor_repository_paths AS owner ON owner.id = repository.owner_actor_id
             JOIN repository_permissions AS permission
               ON permission.repository_id = repository.id AND permission.actor_id = $1
             JOIN issues AS issue
               ON issue.repository_id = repository.id AND issue.number = $4
             JOIN actors AS author ON author.id = issue.author_actor_id
             WHERE owner.handle = $2 AND repository.name = $3
               AND permission.permission IN ('read', 'write')",
            &[&actor_id, &owner.as_str(), &repository.as_str(), &number],
        )
        .await?
        .ok_or(FindIssueError::NotFound)?;
    decode_issue(&row).map_err(FindIssueError::from)
}

/// Lists the newest issues in one readable repository.
///
/// # Errors
///
/// Requires repository read access.
pub async fn list_issues(
    client: &Client,
    actor_id: Uuid,
    owner: &ActorHandle,
    repository: &RepositoryName,
    limit: NonZeroU32,
    state: Option<IssueState>,
) -> Result<Vec<IssueSummaryRecord>, ListIssuesError> {
    let state = state.map(IssueState::as_str);
    let rows = client
        .query(
            "WITH readable_repository AS (
                 SELECT repository.id FROM repositories AS repository
                 JOIN actor_repository_paths AS owner ON owner.id = repository.owner_actor_id
                 JOIN repository_permissions AS permission
                   ON permission.repository_id = repository.id AND permission.actor_id = $1
                 WHERE owner.handle = $2 AND repository.name = $3
                   AND permission.permission IN ('read', 'write')
             )
             SELECT repository.id, issue.id, issue.number, author.handle,
               issue.title, issue.state,
               FLOOR(EXTRACT(EPOCH FROM issue.created_at))::BIGINT
             FROM readable_repository AS repository
             LEFT JOIN LATERAL (
                 SELECT id, number, author_actor_id, title, state, created_at
                 FROM issues WHERE repository_id = repository.id
                   AND ($5::TEXT IS NULL OR state = $5)
                 ORDER BY number DESC LIMIT $4
             ) AS issue ON TRUE
             LEFT JOIN actors AS author ON author.id = issue.author_actor_id
             ORDER BY issue.number DESC",
            &[
                &actor_id,
                &owner.as_str(),
                &repository.as_str(),
                &i64::from(limit.get()),
                &state,
            ],
        )
        .await?;
    if rows.is_empty() {
        return Err(ListIssuesError::PermissionDenied);
    }
    rows.iter()
        .filter_map(|row| match row.try_get::<_, Option<Uuid>>(1) {
            Ok(Some(_)) => Some(parse_listed_issue(row)),
            Ok(None) => None,
            Err(error) => Some(Err(ListIssuesError::Database(error))),
        })
        .collect()
}

fn parse_listed_issue(row: &Row) -> Result<IssueSummaryRecord, ListIssuesError> {
    let number = u64::try_from(row.try_get::<_, i64>(2)?)
        .ok()
        .filter(|number| *number > 0)
        .ok_or(ListIssuesError::InvalidStoredMetadata)?;
    let content = CollaborationContent::issue(row.try_get(4)?, String::new())
        .map_err(|_| ListIssuesError::InvalidStoredMetadata)?;
    Ok(IssueSummaryRecord {
        issue_id: row.try_get(1)?,
        repository_id: row.try_get(0)?,
        number,
        author: ActorHandle::new(row.try_get(3)?)
            .map_err(|_| ListIssuesError::InvalidStoredMetadata)?,
        title: content.title().to_owned(),
        state: IssueState::try_from(row.try_get::<_, &str>(5)?)
            .map_err(|_| ListIssuesError::InvalidStoredMetadata)?,
        created_at_unix_seconds: row.try_get(6)?,
    })
}

/// Creates or idempotently replays one repository issue.
///
/// # Errors
///
/// Requires write permission and rejects conflicting key reuse.
pub async fn create_issue(
    client: &mut Client,
    actor_id: Uuid,
    idempotency_key: Uuid,
    owner: &ActorHandle,
    repository: &RepositoryName,
    content: &CollaborationContent,
) -> Result<IssueRecord, CreateIssueError> {
    let result = execute_create_issue(
        client,
        actor_id,
        idempotency_key,
        owner,
        repository,
        content,
    )
    .await;
    if let Err(error) = &result
        && let Some(reason) = create_issue_rejection_reason(error)
    {
        record_rejected_audit_event(
            client,
            &RejectedRepositoryAudit {
                actor_id,
                owner,
                repository,
                operation: forge_core::RepositoryAuditOperation::CreateIssue,
                target: "issues",
                reason,
                idempotency_key: Some(idempotency_key),
            },
        )
        .await?;
    }
    result
}

async fn execute_create_issue(
    client: &mut Client,
    actor_id: Uuid,
    idempotency_key: Uuid,
    owner: &ActorHandle,
    repository: &RepositoryName,
    content: &CollaborationContent,
) -> Result<IssueRecord, CreateIssueError> {
    let transaction = client.transaction().await?;
    let repository_id = writable_repository(&transaction, actor_id, owner, repository).await?;
    crate::idempotency::lock_actor_key(&transaction, actor_id, idempotency_key).await?;

    if let Some(row) = existing_issue(&transaction, actor_id, idempotency_key).await? {
        let issue = decode_issue(&row).map_err(CreateIssueError::from)?;
        if issue.repository_id() != repository_id
            || issue.content().title() != content.title()
            || issue.content().body() != content.body()
        {
            return Err(CreateIssueError::IdempotencyConflict);
        }
        record_accepted_audit_event(
            &transaction,
            &AcceptedRepositoryAudit {
                repository_id,
                actor_id,
                operation: forge_core::RepositoryAuditOperation::CreateIssue,
                target: &format!("#{}", issue.number()),
                idempotency_key: Some(idempotency_key),
            },
        )
        .await?;
        transaction.commit().await?;
        return Ok(issue);
    }

    let number: i64 = transaction
        .query_one(
            "INSERT INTO issue_counters (repository_id, next_number) VALUES ($1, 2)
             ON CONFLICT (repository_id) DO UPDATE
             SET next_number = issue_counters.next_number + 1 RETURNING next_number - 1",
            &[&repository_id],
        )
        .await?
        .try_get(0)?;
    let row = transaction
        .query_one(
            "INSERT INTO issues
             (id, repository_id, number, author_actor_id, idempotency_key, title, body)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             RETURNING id, repository_id, number,
             (SELECT handle FROM actors WHERE id = author_actor_id), title, body, state,
             FLOOR(EXTRACT(EPOCH FROM created_at))::BIGINT",
            &[
                &Uuid::new_v4(),
                &repository_id,
                &number,
                &actor_id,
                &idempotency_key,
                &content.title(),
                &content.body(),
            ],
        )
        .await?;
    let issue = decode_issue(&row).map_err(CreateIssueError::from)?;
    record_accepted_audit_event(
        &transaction,
        &AcceptedRepositoryAudit {
            repository_id,
            actor_id,
            operation: forge_core::RepositoryAuditOperation::CreateIssue,
            target: &format!("#{}", issue.number()),
            idempotency_key: Some(idempotency_key),
        },
    )
    .await?;
    transaction.commit().await?;
    Ok(issue)
}

const fn create_issue_rejection_reason(error: &CreateIssueError) -> Option<&'static str> {
    match error {
        CreateIssueError::PermissionDenied => Some("permission_denied"),
        CreateIssueError::IdempotencyConflict => Some("idempotency_conflict"),
        CreateIssueError::InvalidStoredMetadata | CreateIssueError::Database(_) => None,
    }
}

async fn writable_repository(
    transaction: &Transaction<'_>,
    actor_id: Uuid,
    owner: &ActorHandle,
    repository: &RepositoryName,
) -> Result<Uuid, CreateIssueError> {
    transaction
        .query_opt(
            "SELECT repository.id FROM repositories AS repository
             JOIN actor_repository_paths AS owner ON owner.id = repository.owner_actor_id
             JOIN repository_permissions AS permission
               ON permission.repository_id = repository.id AND permission.actor_id = $1
             WHERE owner.handle = $2 AND repository.name = $3
               AND permission.permission = 'write'",
            &[&actor_id, &owner.as_str(), &repository.as_str()],
        )
        .await?
        .map(|row| row.try_get(0))
        .transpose()?
        .ok_or(CreateIssueError::PermissionDenied)
}

async fn existing_issue(
    transaction: &Transaction<'_>,
    actor_id: Uuid,
    key: Uuid,
) -> Result<Option<Row>, tokio_postgres::Error> {
    transaction
        .query_opt(
            "SELECT issue.id, issue.repository_id, issue.number, author.handle,
             issue.title, issue.body, issue.state,
             FLOOR(EXTRACT(EPOCH FROM issue.created_at))::BIGINT
             FROM issues AS issue JOIN actors AS author ON author.id = issue.author_actor_id
             WHERE issue.author_actor_id = $1 AND issue.idempotency_key = $2",
            &[&actor_id, &key],
        )
        .await
}

#[derive(Debug, thiserror::Error)]
enum DecodeIssueError {
    #[error("stored issue metadata is invalid")]
    InvalidStoredMetadata,
    #[error(transparent)]
    Database(#[from] tokio_postgres::Error),
}

impl From<DecodeIssueError> for CreateIssueError {
    fn from(error: DecodeIssueError) -> Self {
        match error {
            DecodeIssueError::InvalidStoredMetadata => Self::InvalidStoredMetadata,
            DecodeIssueError::Database(error) => Self::Database(error),
        }
    }
}

impl From<DecodeIssueError> for FindIssueError {
    fn from(error: DecodeIssueError) -> Self {
        match error {
            DecodeIssueError::InvalidStoredMetadata => Self::InvalidStoredMetadata,
            DecodeIssueError::Database(error) => Self::Database(error),
        }
    }
}

fn decode_issue(row: &Row) -> Result<IssueRecord, DecodeIssueError> {
    let number = u64::try_from(row.try_get::<_, i64>(2)?)
        .ok()
        .filter(|number| *number > 0)
        .ok_or(DecodeIssueError::InvalidStoredMetadata)?;
    Ok(IssueRecord {
        issue_id: row.try_get(0)?,
        repository_id: row.try_get(1)?,
        number,
        author: ActorHandle::new(row.try_get(3)?)
            .map_err(|_| DecodeIssueError::InvalidStoredMetadata)?,
        content: CollaborationContent::issue(row.try_get(4)?, row.try_get(5)?)
            .map_err(|_| DecodeIssueError::InvalidStoredMetadata)?,
        state: IssueState::try_from(row.try_get::<_, &str>(6)?)
            .map_err(|_| DecodeIssueError::InvalidStoredMetadata)?,
        created_at_unix_seconds: row.try_get(7)?,
    })
}

/// Input for one idempotent issue-state transition.
#[derive(Clone, Copy)]
pub struct SetIssueStateCommand<'a> {
    /// Authenticated actor performing the transition.
    pub actor_id: Uuid,
    /// Caller-generated retry identity.
    pub idempotency_key: Uuid,
    /// Canonical repository owner.
    pub owner: &'a ActorHandle,
    /// Canonical repository name.
    pub repository: &'a RepositoryName,
    /// Positive repository-local issue number.
    pub issue_number: NonZeroU64,
    /// Requested durable state.
    pub state: IssueState,
}

/// Durable result of one issue-state transition.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IssueStateChangeRecord {
    issue_number: u64,
    state: IssueState,
}

impl IssueStateChangeRecord {
    /// Returns the repository-local issue number.
    #[must_use]
    pub const fn issue_number(self) -> u64 {
        self.issue_number
    }

    /// Returns the requested state recorded by the command.
    #[must_use]
    pub const fn state(self) -> IssueState {
        self.state
    }
}

/// Failure to close or reopen an issue.
#[derive(Debug, thiserror::Error)]
pub enum SetIssueStateError {
    /// The issue does not exist or the actor cannot write its repository.
    #[error("issue not found")]
    NotFound,
    /// The number cannot be represented by the durable schema.
    #[error("issue number exceeds the supported range")]
    InvalidNumber,
    /// The key was reused with different input.
    #[error("idempotency key was already used with different input")]
    IdempotencyConflict,
    /// Stored data violates domain invariants.
    #[error("stored issue state metadata is invalid")]
    InvalidStoredMetadata,
    /// `PostgreSQL` rejected the operation.
    #[error(transparent)]
    Database(#[from] tokio_postgres::Error),
}

/// Closes or reopens one issue idempotently.
///
/// # Errors
///
/// Requires repository write access and rejects conflicting key reuse.
pub async fn set_issue_state(
    client: &mut Client,
    command: &SetIssueStateCommand<'_>,
) -> Result<IssueStateChangeRecord, SetIssueStateError> {
    let result = execute_set_issue_state(client, command).await;
    if let Err(error) = &result
        && let Some(reason) = set_issue_state_rejection_reason(error)
    {
        record_rejected_audit_event(
            client,
            &RejectedRepositoryAudit {
                actor_id: command.actor_id,
                owner: command.owner,
                repository: command.repository,
                operation: issue_state_operation(command.state),
                target: &format!("#{}", command.issue_number),
                reason,
                idempotency_key: Some(command.idempotency_key),
            },
        )
        .await?;
    }
    result
}

async fn execute_set_issue_state(
    client: &mut Client,
    command: &SetIssueStateCommand<'_>,
) -> Result<IssueStateChangeRecord, SetIssueStateError> {
    let number =
        i64::try_from(command.issue_number.get()).map_err(|_| SetIssueStateError::InvalidNumber)?;
    let transaction = client.transaction().await?;
    let repository_id = writable_issue_repository(&transaction, command).await?;
    crate::idempotency::lock_actor_key(&transaction, command.actor_id, command.idempotency_key)
        .await?;
    let (issue_id, previous_state) = locked_issue(&transaction, repository_id, number).await?;

    if let Some(existing) = transaction
        .query_opt(
            "SELECT issue.repository_id, change.issue_id, change.new_state
             FROM issue_state_changes AS change
             JOIN issues AS issue ON issue.id = change.issue_id
             WHERE change.actor_id = $1 AND change.idempotency_key = $2",
            &[&command.actor_id, &command.idempotency_key],
        )
        .await?
    {
        let recorded_state = decode_issue_state(existing.try_get(2)?)?;
        if existing.try_get::<_, Uuid>(0)? != repository_id
            || existing.try_get::<_, Uuid>(1)? != issue_id
            || recorded_state != command.state
        {
            return Err(SetIssueStateError::IdempotencyConflict);
        }
        record_accepted_issue_state_audit(&transaction, repository_id, command).await?;
        transaction.commit().await?;
        return Ok(IssueStateChangeRecord {
            issue_number: command.issue_number.get(),
            state: recorded_state,
        });
    }

    transaction
        .execute(
            "UPDATE issues SET state = $2, updated_at = CURRENT_TIMESTAMP WHERE id = $1",
            &[&issue_id, &command.state.as_str()],
        )
        .await?;
    transaction
        .execute(
            "INSERT INTO issue_state_changes
             (actor_id, idempotency_key, issue_id, previous_state, new_state)
             VALUES ($1, $2, $3, $4, $5)",
            &[
                &command.actor_id,
                &command.idempotency_key,
                &issue_id,
                &previous_state.as_str(),
                &command.state.as_str(),
            ],
        )
        .await?;
    record_accepted_issue_state_audit(&transaction, repository_id, command).await?;
    transaction.commit().await?;
    Ok(IssueStateChangeRecord {
        issue_number: command.issue_number.get(),
        state: command.state,
    })
}

async fn writable_issue_repository(
    transaction: &Transaction<'_>,
    command: &SetIssueStateCommand<'_>,
) -> Result<Uuid, SetIssueStateError> {
    transaction
        .query_opt(
            "SELECT repository.id FROM repositories AS repository
             JOIN actor_repository_paths AS owner ON owner.id = repository.owner_actor_id
             JOIN repository_permissions AS permission
               ON permission.repository_id = repository.id AND permission.actor_id = $1
             WHERE owner.handle = $2 AND repository.name = $3
               AND permission.permission = 'write'",
            &[
                &command.actor_id,
                &command.owner.as_str(),
                &command.repository.as_str(),
            ],
        )
        .await?
        .map(|row| row.try_get(0))
        .transpose()?
        .ok_or(SetIssueStateError::NotFound)
}

async fn locked_issue(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    number: i64,
) -> Result<(Uuid, IssueState), SetIssueStateError> {
    let row = transaction
        .query_opt(
            "SELECT id, state FROM issues
             WHERE repository_id = $1 AND number = $2
             FOR UPDATE",
            &[&repository_id, &number],
        )
        .await?
        .ok_or(SetIssueStateError::NotFound)?;
    Ok((row.try_get(0)?, decode_issue_state(row.try_get(1)?)?))
}

async fn record_accepted_issue_state_audit(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    command: &SetIssueStateCommand<'_>,
) -> Result<(), tokio_postgres::Error> {
    record_accepted_audit_event(
        transaction,
        &AcceptedRepositoryAudit {
            repository_id,
            actor_id: command.actor_id,
            operation: issue_state_operation(command.state),
            target: &format!("#{}", command.issue_number),
            idempotency_key: Some(command.idempotency_key),
        },
    )
    .await
}

const fn issue_state_operation(state: IssueState) -> forge_core::RepositoryAuditOperation {
    match state {
        IssueState::Open => forge_core::RepositoryAuditOperation::ReopenIssue,
        IssueState::Closed => forge_core::RepositoryAuditOperation::CloseIssue,
    }
}

const fn set_issue_state_rejection_reason(error: &SetIssueStateError) -> Option<&'static str> {
    match error {
        SetIssueStateError::NotFound => Some("not_found"),
        SetIssueStateError::InvalidNumber => Some("invalid_number"),
        SetIssueStateError::IdempotencyConflict => Some("idempotency_conflict"),
        SetIssueStateError::InvalidStoredMetadata | SetIssueStateError::Database(_) => None,
    }
}

fn decode_issue_state(value: &str) -> Result<IssueState, SetIssueStateError> {
    IssueState::try_from(value).map_err(|_| SetIssueStateError::InvalidStoredMetadata)
}
