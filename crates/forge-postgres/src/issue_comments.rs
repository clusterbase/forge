use std::num::{NonZeroU32, NonZeroU64};

use forge_core::{ActorHandle, IssueCommentBody, RepositoryName};
use tokio_postgres::{Client, Row, Transaction};
use uuid::Uuid;

use crate::audit_history::{
    AcceptedRepositoryAudit, RejectedRepositoryAudit, record_accepted_audit_event,
    record_rejected_audit_event,
};

/// One durable issue discussion comment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IssueCommentRecord {
    comment_id: Uuid,
    issue_id: Uuid,
    author: ActorHandle,
    body: IssueCommentBody,
    created_at_unix_seconds: i64,
}

impl IssueCommentRecord {
    /// Returns the durable identifier.
    #[must_use]
    pub const fn comment_id(&self) -> Uuid {
        self.comment_id
    }

    /// Returns the parent issue identifier.
    #[must_use]
    pub const fn issue_id(&self) -> Uuid {
        self.issue_id
    }

    /// Returns the author handle.
    #[must_use]
    pub const fn author(&self) -> &ActorHandle {
        &self.author
    }

    /// Returns the validated body.
    #[must_use]
    pub const fn body(&self) -> &IssueCommentBody {
        &self.body
    }

    /// Returns creation time as Unix seconds.
    #[must_use]
    pub const fn created_at_unix_seconds(&self) -> i64 {
        self.created_at_unix_seconds
    }
}

/// One ordered page of issue discussion comments.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IssueCommentPage {
    comments: Vec<IssueCommentRecord>,
    next_after: Option<u64>,
}

/// Validated inputs for one idempotent issue-comment command.
pub struct CreateIssueCommentCommand<'a> {
    /// Authenticated actor creating the comment.
    pub actor_id: Uuid,
    /// Caller-generated identity retained across transport retries.
    pub idempotency_key: Uuid,
    /// Canonical repository owner.
    pub owner: &'a ActorHandle,
    /// Repository name within the owner.
    pub repository: &'a RepositoryName,
    /// Positive repository-local issue number.
    pub issue_number: NonZeroU64,
    /// Validated comment body.
    pub body: &'a IssueCommentBody,
}

/// Validated inputs for one bounded issue-comment query.
pub struct ListIssueCommentsQuery<'a> {
    /// Authenticated actor reading the comments.
    pub actor_id: Uuid,
    /// Canonical repository owner.
    pub owner: &'a ActorHandle,
    /// Repository name within the owner.
    pub repository: &'a RepositoryName,
    /// Positive repository-local issue number.
    pub issue_number: NonZeroU64,
    /// Exclusive durable sequence bound.
    pub after: Option<u64>,
    /// Maximum number of comments returned.
    pub page_size: NonZeroU32,
}

impl IssueCommentPage {
    /// Returns comments in creation order.
    #[must_use]
    pub fn comments(&self) -> &[IssueCommentRecord] {
        &self.comments
    }

    /// Returns the exclusive durable sequence bound for the next page.
    #[must_use]
    pub const fn next_after(&self) -> Option<u64> {
        self.next_after
    }
}

/// Failure to create an issue discussion comment.
#[derive(Debug, thiserror::Error)]
pub enum CreateIssueCommentError {
    /// The issue does not exist or the actor cannot read its repository.
    #[error("issue not found")]
    NotFound,
    /// The issue number cannot be represented by the durable schema.
    #[error("issue number exceeds the supported range")]
    InvalidNumber,
    /// The key was reused with different input.
    #[error("idempotency key was already used with different input")]
    IdempotencyConflict,
    /// Stored data violates domain invariants.
    #[error("stored issue comment metadata is invalid")]
    InvalidStoredMetadata,
    /// `PostgreSQL` rejected the operation.
    #[error(transparent)]
    Database(#[from] tokio_postgres::Error),
}

/// Failure to list issue discussion comments.
#[derive(Debug, thiserror::Error)]
pub enum ListIssueCommentsError {
    /// The issue does not exist or the actor cannot read its repository.
    #[error("issue not found")]
    NotFound,
    /// The issue number or page cursor exceeds the durable schema.
    #[error("issue comment query exceeds the supported range")]
    InvalidNumber,
    /// Stored data violates domain invariants.
    #[error("stored issue comment metadata is invalid")]
    InvalidStoredMetadata,
    /// `PostgreSQL` rejected the operation.
    #[error(transparent)]
    Database(#[from] tokio_postgres::Error),
}

/// Creates or idempotently replays one comment on a readable issue.
///
/// # Errors
///
/// Hides missing and unreadable issues and rejects conflicting key reuse.
pub async fn create_issue_comment(
    client: &mut Client,
    command: &CreateIssueCommentCommand<'_>,
) -> Result<IssueCommentRecord, CreateIssueCommentError> {
    let result = execute_create_issue_comment(client, command).await;
    if let Err(error) = &result
        && let Some(reason) = create_comment_rejection_reason(error)
    {
        record_rejected_audit_event(
            client,
            &RejectedRepositoryAudit {
                actor_id: command.actor_id,
                owner: command.owner,
                repository: command.repository,
                operation: forge_core::RepositoryAuditOperation::CreateIssueComment,
                target: &format!("#{}", command.issue_number),
                reason,
                idempotency_key: Some(command.idempotency_key),
            },
        )
        .await?;
    }
    result
}

async fn execute_create_issue_comment(
    client: &mut Client,
    command: &CreateIssueCommentCommand<'_>,
) -> Result<IssueCommentRecord, CreateIssueCommentError> {
    let issue_number = i64::try_from(command.issue_number.get())
        .map_err(|_| CreateIssueCommentError::InvalidNumber)?;
    let transaction = client.transaction().await?;
    let (repository_id, issue_id) = readable_issue(
        &transaction,
        command.actor_id,
        command.owner,
        command.repository,
        issue_number,
    )
    .await?
    .ok_or(CreateIssueCommentError::NotFound)?;
    crate::idempotency::lock_actor_key(&transaction, command.actor_id, command.idempotency_key)
        .await?;

    if let Some(row) =
        existing_comment(&transaction, command.actor_id, command.idempotency_key).await?
    {
        let (_, comment) = decode_comment(&row).map_err(CreateIssueCommentError::from)?;
        if comment.issue_id() != issue_id || comment.body() != command.body {
            return Err(CreateIssueCommentError::IdempotencyConflict);
        }
        record_accepted_audit_event(
            &transaction,
            &AcceptedRepositoryAudit {
                repository_id,
                actor_id: command.actor_id,
                operation: forge_core::RepositoryAuditOperation::CreateIssueComment,
                target: &format!("#{}", command.issue_number),
                idempotency_key: Some(command.idempotency_key),
            },
        )
        .await?;
        transaction.commit().await?;
        return Ok(comment);
    }

    let row = transaction
        .query_one(
            "INSERT INTO issue_comments
             (id, issue_id, author_actor_id, idempotency_key, body)
             VALUES ($1, $2, $3, $4, $5)
             RETURNING sequence, id, issue_id,
             (SELECT handle FROM actors WHERE id = author_actor_id), body,
             FLOOR(EXTRACT(EPOCH FROM created_at))::BIGINT",
            &[
                &Uuid::new_v4(),
                &issue_id,
                &command.actor_id,
                &command.idempotency_key,
                &command.body.as_str(),
            ],
        )
        .await?;
    let (_, comment) = decode_comment(&row).map_err(CreateIssueCommentError::from)?;
    record_accepted_audit_event(
        &transaction,
        &AcceptedRepositoryAudit {
            repository_id,
            actor_id: command.actor_id,
            operation: forge_core::RepositoryAuditOperation::CreateIssueComment,
            target: &format!("#{}", command.issue_number),
            idempotency_key: Some(command.idempotency_key),
        },
    )
    .await?;
    transaction.commit().await?;
    Ok(comment)
}

const fn create_comment_rejection_reason(error: &CreateIssueCommentError) -> Option<&'static str> {
    match error {
        CreateIssueCommentError::NotFound => Some("not_found"),
        CreateIssueCommentError::InvalidNumber => Some("invalid_number"),
        CreateIssueCommentError::IdempotencyConflict => Some("idempotency_conflict"),
        CreateIssueCommentError::InvalidStoredMetadata | CreateIssueCommentError::Database(_) => {
            None
        }
    }
}

/// Lists one bounded page of comments from a readable issue.
///
/// # Errors
///
/// Hides missing and unreadable issues and rejects invalid cursors.
pub async fn list_issue_comments(
    client: &Client,
    query: &ListIssueCommentsQuery<'_>,
) -> Result<IssueCommentPage, ListIssueCommentsError> {
    let issue_number = i64::try_from(query.issue_number.get())
        .map_err(|_| ListIssueCommentsError::InvalidNumber)?;
    let after = i64::try_from(query.after.unwrap_or_default())
        .map_err(|_| ListIssueCommentsError::InvalidNumber)?;
    let query_limit = i64::from(query.page_size.get()) + 1;
    let rows = client
        .query(
            "WITH readable_issue AS (
                 SELECT issue.id FROM repositories AS repository
                 JOIN actor_repository_paths AS owner ON owner.id = repository.owner_actor_id
                 JOIN repository_permissions AS permission
                   ON permission.repository_id = repository.id AND permission.actor_id = $1
                 JOIN issues AS issue
                   ON issue.repository_id = repository.id AND issue.number = $4
                 WHERE owner.handle = $2 AND repository.name = $3
                   AND permission.permission IN ('read', 'write')
             )
             SELECT issue.id, comment.sequence, comment.id, author.handle,
               comment.body,
               FLOOR(EXTRACT(EPOCH FROM comment.created_at))::BIGINT
             FROM readable_issue AS issue
             LEFT JOIN LATERAL (
                 SELECT sequence, id, author_actor_id, body, created_at
                 FROM issue_comments
                 WHERE issue_id = issue.id AND sequence > $5
                 ORDER BY sequence LIMIT $6
             ) AS comment ON TRUE
             LEFT JOIN actors AS author ON author.id = comment.author_actor_id
             ORDER BY comment.sequence",
            &[
                &query.actor_id,
                &query.owner.as_str(),
                &query.repository.as_str(),
                &issue_number,
                &after,
                &query_limit,
            ],
        )
        .await?;
    if rows.is_empty() {
        return Err(ListIssueCommentsError::NotFound);
    }
    let mut comments = Vec::with_capacity(rows.len());
    for row in rows {
        if row.try_get::<_, Option<i64>>(1)?.is_some() {
            comments.push(decode_listed_comment(&row)?);
        }
    }
    let has_more = comments.len() > query.page_size.get() as usize;
    comments.truncate(query.page_size.get() as usize);
    let next_after = if has_more {
        Some(
            comments
                .last()
                .ok_or(ListIssueCommentsError::InvalidStoredMetadata)?
                .0,
        )
    } else {
        None
    };
    Ok(IssueCommentPage {
        comments: comments.into_iter().map(|(_, comment)| comment).collect(),
        next_after,
    })
}

async fn readable_issue(
    transaction: &Transaction<'_>,
    actor_id: Uuid,
    owner: &ActorHandle,
    repository: &RepositoryName,
    issue_number: i64,
) -> Result<Option<(Uuid, Uuid)>, tokio_postgres::Error> {
    transaction
        .query_opt(
            "SELECT repository.id, issue.id FROM repositories AS repository
             JOIN actor_repository_paths AS owner ON owner.id = repository.owner_actor_id
             JOIN repository_permissions AS permission
               ON permission.repository_id = repository.id AND permission.actor_id = $1
             JOIN issues AS issue
               ON issue.repository_id = repository.id AND issue.number = $4
             WHERE owner.handle = $2 AND repository.name = $3
               AND permission.permission IN ('read', 'write')",
            &[
                &actor_id,
                &owner.as_str(),
                &repository.as_str(),
                &issue_number,
            ],
        )
        .await?
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .transpose()
}

async fn existing_comment(
    transaction: &Transaction<'_>,
    actor_id: Uuid,
    idempotency_key: Uuid,
) -> Result<Option<Row>, tokio_postgres::Error> {
    transaction
        .query_opt(
            "SELECT comment.sequence, comment.id, comment.issue_id, author.handle,
               comment.body,
               FLOOR(EXTRACT(EPOCH FROM comment.created_at))::BIGINT
             FROM issue_comments AS comment
             JOIN actors AS author ON author.id = comment.author_actor_id
             WHERE comment.author_actor_id = $1 AND comment.idempotency_key = $2",
            &[&actor_id, &idempotency_key],
        )
        .await
}

fn decode_listed_comment(row: &Row) -> Result<(u64, IssueCommentRecord), ListIssueCommentsError> {
    let sequence = positive_u64(row.try_get(1)?)?;
    let issue_id = row.try_get(0)?;
    let author = ActorHandle::new(row.try_get(3)?)
        .map_err(|_| ListIssueCommentsError::InvalidStoredMetadata)?;
    let body = IssueCommentBody::new(row.try_get(4)?)
        .map_err(|_| ListIssueCommentsError::InvalidStoredMetadata)?;
    Ok((
        sequence,
        IssueCommentRecord {
            comment_id: row.try_get(2)?,
            issue_id,
            author,
            body,
            created_at_unix_seconds: row.try_get(5)?,
        },
    ))
}

#[derive(Debug, thiserror::Error)]
enum DecodeIssueCommentError {
    #[error("stored issue comment metadata is invalid")]
    InvalidStoredMetadata,
    #[error(transparent)]
    Database(#[from] tokio_postgres::Error),
}

impl From<DecodeIssueCommentError> for CreateIssueCommentError {
    fn from(error: DecodeIssueCommentError) -> Self {
        match error {
            DecodeIssueCommentError::InvalidStoredMetadata => Self::InvalidStoredMetadata,
            DecodeIssueCommentError::Database(error) => Self::Database(error),
        }
    }
}

fn decode_comment(row: &Row) -> Result<(u64, IssueCommentRecord), DecodeIssueCommentError> {
    let sequence = u64::try_from(row.try_get::<_, i64>(0)?)
        .ok()
        .filter(|sequence| *sequence > 0)
        .ok_or(DecodeIssueCommentError::InvalidStoredMetadata)?;
    Ok((
        sequence,
        IssueCommentRecord {
            comment_id: row.try_get(1)?,
            issue_id: row.try_get(2)?,
            author: ActorHandle::new(row.try_get(3)?)
                .map_err(|_| DecodeIssueCommentError::InvalidStoredMetadata)?,
            body: IssueCommentBody::new(row.try_get(4)?)
                .map_err(|_| DecodeIssueCommentError::InvalidStoredMetadata)?,
            created_at_unix_seconds: row.try_get(5)?,
        },
    ))
}

fn positive_u64(value: i64) -> Result<u64, ListIssueCommentsError> {
    u64::try_from(value)
        .ok()
        .filter(|value| *value > 0)
        .ok_or(ListIssueCommentsError::InvalidStoredMetadata)
}
