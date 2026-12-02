use std::num::{NonZeroU32, NonZeroU64};

use forge_core::{
    ActorHandle, ChangeReviewBody, ChangeReviewDecision, ChangeState, RepositoryName,
};
use tokio_postgres::{Client, GenericClient, Row, Transaction};
use uuid::Uuid;

use crate::audit_history::{
    AcceptedRepositoryAudit, RejectedRepositoryAudit, record_accepted_audit_event,
    record_rejected_audit_event,
};

/// Inputs for one idempotent review of an exact change revision.
pub struct CreateChangeReviewCommand<'a> {
    /// Authenticated actor submitting the review.
    pub actor_id: Uuid,
    /// Actor holding the validated repository grant.
    pub grant_actor_id: Uuid,
    /// Caller-generated identity retained across transport retries.
    pub idempotency_key: Uuid,
    /// Canonical repository owner.
    pub owner: &'a ActorHandle,
    /// Repository name within the owner.
    pub repository: &'a RepositoryName,
    /// Positive repository-local change number.
    pub change_number: NonZeroU64,
    /// Exact current change revision being reviewed.
    pub revision_number: NonZeroU64,
    /// Explicit review outcome.
    pub decision: ChangeReviewDecision,
    /// Optional validated review body.
    pub body: Option<&'a ChangeReviewBody>,
}

/// Inputs for one bounded review-history query.
pub struct ListChangeReviewsQuery<'a> {
    /// Authenticated actor reading the reviews.
    pub actor_id: Uuid,
    /// Canonical repository owner.
    pub owner: &'a ActorHandle,
    /// Repository name within the owner.
    pub repository: &'a RepositoryName,
    /// Positive repository-local change number.
    pub change_number: NonZeroU64,
    /// Exclusive durable sequence bound for older reviews.
    pub before: Option<u64>,
    /// Maximum reviews returned.
    pub page_size: NonZeroU32,
}

/// One durable revision-pinned review.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChangeReviewRecord {
    review_id: Uuid,
    change_id: Uuid,
    revision_number: NonZeroU64,
    reviewer: ActorHandle,
    decision: ChangeReviewDecision,
    body: Option<ChangeReviewBody>,
    is_current: bool,
    created_at_unix_seconds: i64,
}

impl ChangeReviewRecord {
    /// Returns the durable review identifier.
    #[must_use]
    pub const fn review_id(&self) -> Uuid {
        self.review_id
    }
    /// Returns the reviewed change identifier.
    #[must_use]
    pub const fn change_id(&self) -> Uuid {
        self.change_id
    }
    /// Returns the exact reviewed revision number.
    #[must_use]
    pub const fn revision_number(&self) -> NonZeroU64 {
        self.revision_number
    }
    /// Returns the reviewer handle.
    #[must_use]
    pub const fn reviewer(&self) -> &ActorHandle {
        &self.reviewer
    }
    /// Returns the explicit review outcome.
    #[must_use]
    pub const fn decision(&self) -> ChangeReviewDecision {
        self.decision
    }
    /// Returns the optional review body.
    #[must_use]
    pub const fn body(&self) -> Option<&ChangeReviewBody> {
        self.body.as_ref()
    }
    /// Returns whether the review targets the current change revision.
    #[must_use]
    pub const fn is_current(&self) -> bool {
        self.is_current
    }
    /// Returns creation time as Unix seconds.
    #[must_use]
    pub const fn created_at_unix_seconds(&self) -> i64 {
        self.created_at_unix_seconds
    }
}

/// One ordered page of revision-pinned reviews.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChangeReviewPage {
    reviews: Vec<ChangeReviewRecord>,
    next_before: Option<u64>,
    current_revision_number: NonZeroU64,
}

impl ChangeReviewPage {
    /// Returns reviews from newest to oldest.
    #[must_use]
    pub fn reviews(&self) -> &[ChangeReviewRecord] {
        &self.reviews
    }
    /// Returns the exclusive durable sequence bound for the next page.
    #[must_use]
    pub const fn next_before(&self) -> Option<u64> {
        self.next_before
    }
    /// Returns the current revision used to classify review freshness.
    #[must_use]
    pub const fn current_revision_number(&self) -> NonZeroU64 {
        self.current_revision_number
    }
}

/// Failure to submit a change review.
#[derive(Debug, thiserror::Error)]
pub enum CreateChangeReviewError {
    /// The change does not exist or is unreadable.
    #[error("change not found")]
    NotFound,
    /// The change is no longer open.
    #[error("only an open change can be reviewed")]
    NotOpen,
    /// The requested revision is no longer current.
    #[error("change revision is stale")]
    StaleRevision,
    /// The change author attempted to approve their own work.
    #[error("change authors cannot approve their own changes")]
    SelfApproval,
    /// Written feedback was omitted for a decision that requires it.
    #[error("review body is required for this decision")]
    BodyRequired,
    /// The key was reused with different input.
    #[error("idempotency key was already used with different input")]
    IdempotencyConflict,
    /// A number exceeds the durable schema.
    #[error("change review number exceeds the supported range")]
    InvalidNumber,
    /// Stored data violates domain invariants.
    #[error("stored change review metadata is invalid")]
    InvalidStoredMetadata,
    /// `PostgreSQL` rejected the operation.
    #[error(transparent)]
    Database(#[from] tokio_postgres::Error),
}

/// Failure to list change reviews.
#[derive(Debug, thiserror::Error)]
pub enum ListChangeReviewsError {
    /// The change does not exist or is unreadable.
    #[error("change not found")]
    NotFound,
    /// A number or cursor exceeds the durable schema.
    #[error("change review query exceeds the supported range")]
    InvalidNumber,
    /// Stored data violates domain invariants.
    #[error("stored change review metadata is invalid")]
    InvalidStoredMetadata,
    /// `PostgreSQL` rejected the operation.
    #[error(transparent)]
    Database(#[from] tokio_postgres::Error),
}

/// Submits or idempotently replays one review.
///
/// # Errors
///
/// Returns a typed review error when authorization, change state, revision,
/// idempotency, stored metadata, or database validation fails.
pub async fn create_change_review(
    client: &mut Client,
    command: &CreateChangeReviewCommand<'_>,
) -> Result<ChangeReviewRecord, CreateChangeReviewError> {
    let result = execute_create_change_review(client, command).await;
    if let Err(error) = &result
        && let Some(reason) = rejection_reason(error)
    {
        record_rejected_audit_event(
            client,
            &RejectedRepositoryAudit {
                actor_id: command.actor_id,
                owner: command.owner,
                repository: command.repository,
                operation: forge_core::RepositoryAuditOperation::CreateChangeReview,
                target: &format!("!{}", command.change_number),
                reason,
                idempotency_key: Some(command.idempotency_key),
            },
        )
        .await?;
    }
    result
}

async fn execute_create_change_review(
    client: &mut Client,
    command: &CreateChangeReviewCommand<'_>,
) -> Result<ChangeReviewRecord, CreateChangeReviewError> {
    if command.decision.requires_body() && command.body.is_none() {
        return Err(CreateChangeReviewError::BodyRequired);
    }
    let change_number = database_number(command.change_number)?;
    let revision_number = database_number(command.revision_number)?;
    let body = command.body.map_or("", ChangeReviewBody::as_str);
    let transaction = client.transaction().await?;
    let target = review_target(&transaction, command, change_number).await?;
    crate::idempotency::lock_actor_key(&transaction, command.actor_id, command.idempotency_key)
        .await?;
    if let Some(row) = existing_review(
        &transaction,
        command.actor_id,
        command.idempotency_key,
        target.current_revision,
    )
    .await?
    {
        let review = decode_review(&row)?;
        if review.change_id() != target.change_id
            || review.revision_number() != command.revision_number
            || review.decision() != command.decision
            || review.body().map_or("", ChangeReviewBody::as_str) != body
        {
            return Err(CreateChangeReviewError::IdempotencyConflict);
        }
        audit_accepted(&transaction, target.repository_id, command).await?;
        transaction.commit().await?;
        return Ok(review);
    }
    if target.state != ChangeState::Open {
        return Err(CreateChangeReviewError::NotOpen);
    }
    if target.current_revision != revision_number {
        return Err(CreateChangeReviewError::StaleRevision);
    }
    if target.author_actor_id == command.actor_id
        && command.decision == ChangeReviewDecision::Approve
    {
        return Err(CreateChangeReviewError::SelfApproval);
    }
    let row = transaction
        .query_one(
            "INSERT INTO change_reviews \
             (id, change_id, revision_number, reviewer_actor_id, idempotency_key, decision, body) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) \
             RETURNING id, change_id, revision_number, \
               (SELECT handle FROM actors WHERE id = reviewer_actor_id), \
               decision, body, TRUE, FLOOR(EXTRACT(EPOCH FROM created_at))::BIGINT",
            &[
                &Uuid::new_v4(),
                &target.change_id,
                &revision_number,
                &command.actor_id,
                &command.idempotency_key,
                &command.decision.as_str(),
                &body,
            ],
        )
        .await?;
    let review = decode_review(&row)?;
    audit_accepted(&transaction, target.repository_id, command).await?;
    transaction.commit().await?;
    Ok(review)
}

const fn rejection_reason(error: &CreateChangeReviewError) -> Option<&'static str> {
    match error {
        CreateChangeReviewError::NotFound => Some("not_found"),
        CreateChangeReviewError::NotOpen => Some("not_open"),
        CreateChangeReviewError::StaleRevision => Some("stale_revision"),
        CreateChangeReviewError::SelfApproval => Some("self_approval"),
        CreateChangeReviewError::BodyRequired => Some("body_required"),
        CreateChangeReviewError::IdempotencyConflict => Some("idempotency_conflict"),
        CreateChangeReviewError::InvalidNumber => Some("invalid_number"),
        CreateChangeReviewError::InvalidStoredMetadata | CreateChangeReviewError::Database(_) => {
            None
        }
    }
}

async fn audit_accepted(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    command: &CreateChangeReviewCommand<'_>,
) -> Result<(), tokio_postgres::Error> {
    record_accepted_audit_event(
        transaction,
        &AcceptedRepositoryAudit {
            repository_id,
            actor_id: command.actor_id,
            operation: forge_core::RepositoryAuditOperation::CreateChangeReview,
            target: &format!("!{}", command.change_number),
            idempotency_key: Some(command.idempotency_key),
        },
    )
    .await
}

/// Lists one bounded page of reviews from a readable change.
///
/// # Errors
///
/// Returns a typed listing error when the change is unreadable, a number is
/// unsupported, stored metadata is invalid, or the database query fails.
pub async fn list_change_reviews(
    client: &(impl GenericClient + Sync),
    query: &ListChangeReviewsQuery<'_>,
) -> Result<ChangeReviewPage, ListChangeReviewsError> {
    let change_number = i64::try_from(query.change_number.get())
        .map_err(|_| ListChangeReviewsError::InvalidNumber)?;
    let before = query
        .before
        .map(i64::try_from)
        .transpose()
        .map_err(|_| ListChangeReviewsError::InvalidNumber)?;
    let limit = i64::from(query.page_size.get()) + 1;
    let rows = client
        .query(
            "WITH readable_change AS ( \
               SELECT change.id, latest.number AS current_revision \
               FROM repositories AS repository \
               JOIN actor_repository_paths AS owner ON owner.id = repository.owner_actor_id \
               JOIN repository_permissions AS permission \
                 ON permission.repository_id = repository.id AND permission.actor_id = $1 \
               JOIN changes AS change \
                 ON change.repository_id = repository.id AND change.number = $4 \
               JOIN LATERAL ( \
                 SELECT number FROM change_revisions WHERE change_id = change.id \
                 ORDER BY number DESC LIMIT 1 \
               ) AS latest ON TRUE \
               WHERE owner.handle = $2 AND repository.name = $3 \
                 AND permission.permission IN ('read', 'write') \
             ) \
             SELECT change.id, change.current_revision, review.sequence, review.id, review.change_id, \
               review.revision_number, reviewer.handle, review.decision, review.body, \
               review.revision_number = change.current_revision, \
               FLOOR(EXTRACT(EPOCH FROM review.created_at))::BIGINT \
             FROM readable_change AS change \
             LEFT JOIN LATERAL ( \
               SELECT sequence, id, change_id, revision_number, reviewer_actor_id, \
                 decision, body, created_at \
               FROM change_reviews WHERE change_id = change.id \
                 AND ($5::BIGINT IS NULL OR sequence < $5) \
               ORDER BY sequence DESC LIMIT $6 \
             ) AS review ON TRUE \
             LEFT JOIN actors AS reviewer ON reviewer.id = review.reviewer_actor_id \
             ORDER BY review.sequence DESC",
            &[
                &query.actor_id,
                &query.owner.as_str(),
                &query.repository.as_str(),
                &change_number,
                &before,
                &limit,
            ],
        )
        .await?;
    if rows.is_empty() {
        return Err(ListChangeReviewsError::NotFound);
    }
    let mut reviews = Vec::with_capacity(rows.len());
    for row in &rows {
        if row.try_get::<_, Option<i64>>(2)?.is_some() {
            reviews.push(decode_listed_review(row)?);
        }
    }
    let has_more = reviews.len() > query.page_size.get() as usize;
    reviews.truncate(query.page_size.get() as usize);
    let next_before = if has_more {
        Some(
            reviews
                .last()
                .ok_or(ListChangeReviewsError::InvalidStoredMetadata)?
                .0,
        )
    } else {
        None
    };
    Ok(ChangeReviewPage {
        reviews: reviews.into_iter().map(|(_, review)| review).collect(),
        next_before,
        current_revision_number: NonZeroU64::new(list_positive(rows[0].try_get(1)?)?)
            .ok_or(ListChangeReviewsError::InvalidStoredMetadata)?,
    })
}

struct ReviewTarget {
    repository_id: Uuid,
    change_id: Uuid,
    author_actor_id: Uuid,
    state: ChangeState,
    current_revision: i64,
}

async fn review_target(
    transaction: &Transaction<'_>,
    command: &CreateChangeReviewCommand<'_>,
    change_number: i64,
) -> Result<ReviewTarget, CreateChangeReviewError> {
    let repository_id: Uuid = transaction
        .query_opt(
            "SELECT repository.id \
             FROM repositories AS repository \
             JOIN actor_repository_paths AS owner ON owner.id = repository.owner_actor_id \
             JOIN repository_permissions AS permission \
               ON permission.repository_id = repository.id AND permission.actor_id = $1 \
             WHERE owner.handle = $2 AND repository.name = $3 \
               AND permission.permission IN ('read', 'write') \
             FOR UPDATE OF repository",
            &[
                &command.grant_actor_id,
                &command.owner.as_str(),
                &command.repository.as_str(),
            ],
        )
        .await?
        .ok_or(CreateChangeReviewError::NotFound)?
        .try_get(0)?;
    let row = transaction
        .query_opt(
            "SELECT change.id, change.author_actor_id, change.state, latest.number \
             FROM changes AS change \
             JOIN LATERAL ( \
               SELECT number FROM change_revisions WHERE change_id = change.id \
               ORDER BY number DESC LIMIT 1 \
             ) AS latest ON TRUE \
             WHERE change.repository_id = $1 AND change.number = $2 \
             FOR UPDATE OF change",
            &[&repository_id, &change_number],
        )
        .await?
        .ok_or(CreateChangeReviewError::NotFound)?;
    Ok(ReviewTarget {
        repository_id,
        change_id: row.try_get(0)?,
        author_actor_id: row.try_get(1)?,
        state: ChangeState::try_from(row.try_get::<_, &str>(2)?)
            .map_err(|_| CreateChangeReviewError::InvalidStoredMetadata)?,
        current_revision: row.try_get(3)?,
    })
}

async fn existing_review(
    transaction: &Transaction<'_>,
    actor_id: Uuid,
    idempotency_key: Uuid,
    current_revision: i64,
) -> Result<Option<Row>, tokio_postgres::Error> {
    transaction
        .query_opt(
            "SELECT review.id, review.change_id, review.revision_number, reviewer.handle, \
               review.decision, review.body, review.revision_number = $3, \
               FLOOR(EXTRACT(EPOCH FROM review.created_at))::BIGINT \
             FROM change_reviews AS review \
             JOIN actors AS reviewer ON reviewer.id = review.reviewer_actor_id \
             WHERE review.reviewer_actor_id = $1 AND review.idempotency_key = $2",
            &[&actor_id, &idempotency_key, &current_revision],
        )
        .await
}

fn decode_review(row: &Row) -> Result<ChangeReviewRecord, CreateChangeReviewError> {
    let body: &str = row.try_get(5)?;
    Ok(ChangeReviewRecord {
        review_id: row.try_get(0)?,
        change_id: row.try_get(1)?,
        revision_number: positive_number(row.try_get(2)?)?,
        reviewer: ActorHandle::new(row.try_get(3)?)
            .map_err(|_| CreateChangeReviewError::InvalidStoredMetadata)?,
        decision: ChangeReviewDecision::try_from(row.try_get::<_, &str>(4)?)
            .map_err(|_| CreateChangeReviewError::InvalidStoredMetadata)?,
        body: if body.is_empty() {
            None
        } else {
            Some(
                ChangeReviewBody::new(body.to_owned())
                    .map_err(|_| CreateChangeReviewError::InvalidStoredMetadata)?,
            )
        },
        is_current: row.try_get(6)?,
        created_at_unix_seconds: row.try_get(7)?,
    })
}

fn decode_listed_review(row: &Row) -> Result<(u64, ChangeReviewRecord), ListChangeReviewsError> {
    let sequence = list_positive(row.try_get(2)?)?;
    let body: &str = row.try_get(8)?;
    Ok((
        sequence,
        ChangeReviewRecord {
            review_id: row.try_get(3)?,
            change_id: row.try_get(4)?,
            revision_number: NonZeroU64::new(list_positive(row.try_get(5)?)?)
                .ok_or(ListChangeReviewsError::InvalidStoredMetadata)?,
            reviewer: ActorHandle::new(row.try_get(6)?)
                .map_err(|_| ListChangeReviewsError::InvalidStoredMetadata)?,
            decision: ChangeReviewDecision::try_from(row.try_get::<_, &str>(7)?)
                .map_err(|_| ListChangeReviewsError::InvalidStoredMetadata)?,
            body: if body.is_empty() {
                None
            } else {
                Some(
                    ChangeReviewBody::new(body.to_owned())
                        .map_err(|_| ListChangeReviewsError::InvalidStoredMetadata)?,
                )
            },
            is_current: row.try_get(9)?,
            created_at_unix_seconds: row.try_get(10)?,
        },
    ))
}

fn database_number(number: NonZeroU64) -> Result<i64, CreateChangeReviewError> {
    i64::try_from(number.get()).map_err(|_| CreateChangeReviewError::InvalidNumber)
}

fn positive_number(value: i64) -> Result<NonZeroU64, CreateChangeReviewError> {
    u64::try_from(value)
        .ok()
        .and_then(NonZeroU64::new)
        .ok_or(CreateChangeReviewError::InvalidStoredMetadata)
}

fn list_positive(value: i64) -> Result<u64, ListChangeReviewsError> {
    u64::try_from(value)
        .ok()
        .filter(|value| *value > 0)
        .ok_or(ListChangeReviewsError::InvalidStoredMetadata)
}
