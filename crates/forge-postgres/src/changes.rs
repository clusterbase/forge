use std::num::NonZeroU64;

use forge_core::{
    ActorHandle, ChangeIssueLink, ChangeIssueRelation, ChangeSlice, ChangeSliceKind,
    ChangeSliceParent, ChangeState, CollaborationContent, GitObjectId, GitRefName,
    MAX_CHANGE_ISSUE_LINKS, RepositoryName,
};
use tokio_postgres::{Client, GenericClient, Row, Transaction};
use uuid::Uuid;

use crate::audit_history::{RejectedRepositoryAudit, record_rejected_audit_event};
use crate::change_audit;

/// One immutable base/head revision of a change.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChangeRevisionRecord {
    number: u64,
    base_ref_name: GitRefName,
    base_commit_id: GitObjectId,
    base_generation: i64,
    head_ref_name: GitRefName,
    head_commit_id: GitObjectId,
    head_generation: i64,
}

impl ChangeRevisionRecord {
    /// Returns the change-local revision number.
    #[must_use]
    pub const fn number(&self) -> u64 {
        self.number
    }
    /// Returns the base branch ref.
    #[must_use]
    pub const fn base_ref_name(&self) -> &GitRefName {
        &self.base_ref_name
    }
    /// Returns the exact base commit.
    #[must_use]
    pub const fn base_commit_id(&self) -> GitObjectId {
        self.base_commit_id
    }
    /// Returns the generation that published the base ref.
    #[must_use]
    pub const fn base_generation(&self) -> i64 {
        self.base_generation
    }
    /// Returns the head branch ref.
    #[must_use]
    pub const fn head_ref_name(&self) -> &GitRefName {
        &self.head_ref_name
    }
    /// Returns the exact head commit.
    #[must_use]
    pub const fn head_commit_id(&self) -> GitObjectId {
        self.head_commit_id
    }
    /// Returns the generation that published the head ref.
    #[must_use]
    pub const fn head_generation(&self) -> i64 {
        self.head_generation
    }
}

/// One durable repository change at its selected immutable revision.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChangeRecord {
    change_id: Uuid,
    repository_id: Uuid,
    number: u64,
    author: ActorHandle,
    content: CollaborationContent,
    state: ChangeState,
    revision: ChangeRevisionRecord,
    issue_links: Vec<ChangeIssueLink>,
    dependency_numbers: Vec<NonZeroU64>,
    slices: Vec<ChangeSlice>,
    slice_parent: Option<ChangeSliceParent>,
    created_at_unix_seconds: i64,
}

/// Validated inputs for one idempotent change-creation command.
pub struct CreateChangeCommand<'a> {
    /// Authenticated actor creating the change.
    pub actor_id: Uuid,
    /// Actor holding the repository grant validated for this request.
    pub grant_actor_id: Uuid,
    /// Caller-generated identity retained across transport retries.
    pub idempotency_key: Uuid,
    /// Canonical repository owner.
    pub owner: &'a ActorHandle,
    /// Repository name within the owner.
    pub repository: &'a RepositoryName,
    /// Validated title and body.
    pub content: &'a CollaborationContent,
    /// Explicit base branch, or `None` for the repository default.
    pub base_ref_name: Option<&'a GitRefName>,
    /// Published head branch.
    pub head_ref_name: &'a GitRefName,
    /// Explicit issue relationships.
    pub issue_links: &'a [ChangeIssueLink],
}

impl ChangeRecord {
    /// Returns the durable identifier.
    #[must_use]
    pub const fn change_id(&self) -> Uuid {
        self.change_id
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
    /// Returns the creating actor's handle.
    #[must_use]
    pub const fn author(&self) -> &ActorHandle {
        &self.author
    }
    /// Returns the validated title and body.
    #[must_use]
    pub const fn content(&self) -> &CollaborationContent {
        &self.content
    }
    /// Returns the durable lifecycle state.
    #[must_use]
    pub const fn state(&self) -> ChangeState {
        self.state
    }
    /// Returns the immutable current revision.
    #[must_use]
    pub const fn revision(&self) -> &ChangeRevisionRecord {
        &self.revision
    }
    /// Returns issue links in ascending issue-number order.
    #[must_use]
    pub fn issue_links(&self) -> &[ChangeIssueLink] {
        &self.issue_links
    }
    /// Returns direct dependencies in their declared order.
    #[must_use]
    pub fn dependency_numbers(&self) -> &[NonZeroU64] {
        &self.dependency_numbers
    }
    /// Returns review slices ordered by repository-local number.
    #[must_use]
    pub fn slices(&self) -> &[ChangeSlice] {
        &self.slices
    }
    /// Returns this review slice's parent relationship, when present.
    #[must_use]
    pub const fn slice_parent(&self) -> Option<ChangeSliceParent> {
        self.slice_parent
    }
    /// Returns creation time as Unix seconds.
    #[must_use]
    pub const fn created_at_unix_seconds(&self) -> i64 {
        self.created_at_unix_seconds
    }
}

/// Failure to create a change.
#[derive(Debug, thiserror::Error)]
pub enum CreateChangeError {
    /// The actor lacks repository write permission.
    #[error("repository write access is required")]
    PermissionDenied,
    /// The idempotency key was reused with different input.
    #[error("idempotency key was already used with different input")]
    IdempotencyConflict,
    /// The base branch is not published.
    #[error("base branch is not published")]
    BaseNotFound,
    /// The head branch is not published.
    #[error("head branch is not published")]
    HeadNotFound,
    /// Base and head identify the same branch or commit.
    #[error("base and head must identify different published commits")]
    EmptyRevision,
    /// A linked issue is missing from the repository.
    #[error("one or more linked issues were not found")]
    IssueNotFound,
    /// One issue number appeared more than once.
    #[error("an issue can be linked only once")]
    DuplicateIssue,
    /// The command exceeded the issue-link bound.
    #[error("change has too many issue links")]
    TooManyIssueLinks,
    /// A supplied ref was not a branch.
    #[error("change refs must identify fully qualified branches")]
    InvalidBranch,
    /// An issue number exceeded the `PostgreSQL` range.
    #[error("issue number exceeds the supported range")]
    InvalidIssueNumber,
    /// Stored metadata violates domain invariants.
    #[error("stored change metadata is invalid")]
    InvalidStoredMetadata,
    /// `PostgreSQL` rejected the operation.
    #[error(transparent)]
    Database(#[from] tokio_postgres::Error),
}

/// Failure to find one readable repository change.
#[derive(Debug, thiserror::Error)]
pub enum FindChangeError {
    /// The change does not exist or the actor cannot read its repository.
    #[error("change not found")]
    NotFound,
    /// The requested number exceeded the `PostgreSQL` range.
    #[error("change number exceeds the supported range")]
    InvalidNumber,
    /// Stored metadata violates domain invariants.
    #[error("stored change metadata is invalid")]
    InvalidStoredMetadata,
    /// `PostgreSQL` rejected the operation.
    #[error(transparent)]
    Database(#[from] tokio_postgres::Error),
}

/// Finds one repository change when the actor can read its repository.
///
/// # Errors
///
/// Hides missing and unreadable changes behind the same error.
pub async fn find_change(
    client: &Client,
    actor_id: Uuid,
    owner: &ActorHandle,
    repository: &RepositoryName,
    number: std::num::NonZeroU64,
) -> Result<ChangeRecord, FindChangeError> {
    let number = i64::try_from(number.get()).map_err(|_| FindChangeError::InvalidNumber)?;
    let row = client
        .query_opt(
            "SELECT change.id, change.repository_id, change.number, author.handle, \
             change.title, change.body, \
             FLOOR(EXTRACT(EPOCH FROM change.created_at))::BIGINT, \
             revision.number, revision.base_ref_name, revision.base_commit_id, \
             revision.base_generation, revision.head_ref_name, revision.head_commit_id, \
             revision.head_generation, change.state \
             FROM changes AS change \
             JOIN repositories AS repository ON repository.id = change.repository_id \
             JOIN actor_repository_paths AS owner ON owner.id = repository.owner_actor_id \
             JOIN repository_permissions AS permission \
               ON permission.repository_id = repository.id AND permission.actor_id = $1 \
             JOIN actors AS author ON author.id = change.author_actor_id \
             JOIN LATERAL ( \
               SELECT candidate.* FROM change_revisions AS candidate \
               WHERE candidate.change_id = change.id \
               ORDER BY candidate.number DESC LIMIT 1 \
             ) AS revision ON TRUE \
             WHERE owner.handle = $2 AND repository.name = $3 AND change.number = $4 \
               AND permission.permission IN ('read', 'write')",
            &[&actor_id, &owner.as_str(), &repository.as_str(), &number],
        )
        .await?
        .ok_or(FindChangeError::NotFound)?;
    let change_id = row.try_get(0)?;
    let issue_links = load_issue_links(client, change_id)
        .await
        .map_err(map_find_decode_error)?;
    let dependency_numbers = load_dependency_numbers(client, change_id)
        .await
        .map_err(map_find_decode_error)?;
    let slices = load_slices(client, change_id)
        .await
        .map_err(map_find_decode_error)?;
    let slice_parent = load_slice_parent(client, change_id)
        .await
        .map_err(map_find_decode_error)?;
    decode_change(&row, issue_links, dependency_numbers, slices, slice_parent)
        .map_err(map_find_decode_error)
}

fn map_find_decode_error(error: CreateChangeError) -> FindChangeError {
    match error {
        CreateChangeError::Database(error) => FindChangeError::Database(error),
        _ => FindChangeError::InvalidStoredMetadata,
    }
}

/// Creates or idempotently replays one repository change.
///
/// # Errors
///
/// Requires write permission and valid, distinct published base and head refs.
pub async fn create_change(
    client: &mut Client,
    command: &CreateChangeCommand<'_>,
) -> Result<ChangeRecord, CreateChangeError> {
    let result = execute_create_change(client, command).await;
    if let Err(error) = &result
        && let Some(reason) = change_audit::rejection_reason(error)
    {
        record_rejected_audit_event(
            client,
            &RejectedRepositoryAudit {
                actor_id: command.actor_id,
                owner: command.owner,
                repository: command.repository,
                operation: forge_core::RepositoryAuditOperation::CreateChange,
                target: "changes",
                reason,
                idempotency_key: Some(command.idempotency_key),
            },
        )
        .await?;
    }
    result
}

async fn execute_create_change(
    client: &mut Client,
    command: &CreateChangeCommand<'_>,
) -> Result<ChangeRecord, CreateChangeError> {
    let issue_links = canonical_issue_links(command.issue_links)?;
    let transaction = client.transaction().await?;
    let (repository_id, default_ref_name, author) = writable_repository(
        &transaction,
        command.grant_actor_id,
        command.actor_id,
        command.owner,
        command.repository,
    )
    .await?;
    let base_ref_name = command.base_ref_name.unwrap_or(&default_ref_name);
    validate_branch_pair(base_ref_name, command.head_ref_name)?;
    crate::idempotency::lock_actor_key(&transaction, command.actor_id, command.idempotency_key)
        .await?;

    if let Some((existing, requested_base_ref_name)) =
        existing_change(&transaction, command.actor_id, command.idempotency_key).await?
    {
        if existing.repository_id() != repository_id
            || existing.content() != command.content
            || requested_base_ref_name.as_ref() != command.base_ref_name
            || existing.revision().head_ref_name() != command.head_ref_name
            || existing.issue_links() != issue_links
        {
            return Err(CreateChangeError::IdempotencyConflict);
        }
        change_audit::record_accepted(&transaction, repository_id, command, existing.number())
            .await?;
        transaction.commit().await?;
        return Ok(existing);
    }
    let (base_commit_id, base_generation, head_commit_id, head_generation) = resolve_revision(
        &transaction,
        repository_id,
        base_ref_name,
        command.head_ref_name,
    )
    .await?;
    if base_commit_id == head_commit_id {
        return Err(CreateChangeError::EmptyRevision);
    }
    let revision = ChangeRevisionRecord {
        number: 1,
        base_ref_name: base_ref_name.clone(),
        base_commit_id,
        base_generation,
        head_ref_name: command.head_ref_name.clone(),
        head_commit_id,
        head_generation,
    };
    let change = persist_new_change(
        &transaction,
        repository_id,
        author,
        command,
        revision,
        issue_links,
    )
    .await?;
    change_audit::record_accepted(&transaction, repository_id, command, change.number()).await?;
    transaction.commit().await?;
    Ok(change)
}

async fn persist_new_change(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    author: ActorHandle,
    command: &CreateChangeCommand<'_>,
    revision: ChangeRevisionRecord,
    issue_links: Vec<ChangeIssueLink>,
) -> Result<ChangeRecord, CreateChangeError> {
    let change_id = Uuid::new_v4();
    let number: i64 = transaction
        .query_one(
            "INSERT INTO change_counters (repository_id, next_number) VALUES ($1, 2) \
             ON CONFLICT (repository_id) DO UPDATE \
             SET next_number = change_counters.next_number + 1 RETURNING next_number - 1",
            &[&repository_id],
        )
        .await?
        .try_get(0)?;
    let created_at_unix_seconds: i64 = transaction
        .query_one(
            "INSERT INTO changes \
             (id, repository_id, number, author_actor_id, idempotency_key, title, body, \
              requested_base_ref_name, head_ref_name) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
             RETURNING FLOOR(EXTRACT(EPOCH FROM created_at))::BIGINT",
            &[
                &change_id,
                &repository_id,
                &number,
                &command.actor_id,
                &command.idempotency_key,
                &command.content.title(),
                &command.content.body(),
                &command.base_ref_name.map(GitRefName::as_str),
                &command.head_ref_name.as_str(),
            ],
        )
        .await?
        .try_get(0)?;
    transaction
        .execute(
            "INSERT INTO change_revisions \
             (change_id, repository_id, object_format, number, \
              base_ref_name, base_commit_id, base_generation, \
              head_ref_name, head_commit_id, head_generation) \
             VALUES ($1, $2, 'sha1', 1, $3, $4, $5, $6, $7, $8)",
            &[
                &change_id,
                &repository_id,
                &revision.base_ref_name().as_str(),
                &revision.base_commit_id().as_bytes().as_slice(),
                &revision.base_generation(),
                &revision.head_ref_name().as_str(),
                &revision.head_commit_id().as_bytes().as_slice(),
                &revision.head_generation(),
            ],
        )
        .await?;
    insert_issue_links(transaction, change_id, repository_id, &issue_links).await?;
    let number = positive_u64(number)?;
    Ok(ChangeRecord {
        change_id,
        repository_id,
        number,
        author,
        content: command.content.clone(),
        state: ChangeState::Open,
        revision,
        issue_links,
        dependency_numbers: Vec::new(),
        slices: Vec::new(),
        slice_parent: None,
        created_at_unix_seconds,
    })
}

fn canonical_issue_links(
    issue_links: &[ChangeIssueLink],
) -> Result<Vec<ChangeIssueLink>, CreateChangeError> {
    if issue_links.len() > MAX_CHANGE_ISSUE_LINKS {
        return Err(CreateChangeError::TooManyIssueLinks);
    }
    let mut links = issue_links.to_vec();
    links.sort_unstable_by_key(|link| link.number());
    if links
        .windows(2)
        .any(|pair| pair[0].number() == pair[1].number())
    {
        return Err(CreateChangeError::DuplicateIssue);
    }
    Ok(links)
}

fn validate_branch_pair(
    base_ref_name: &GitRefName,
    head_ref_name: &GitRefName,
) -> Result<(), CreateChangeError> {
    if !base_ref_name.as_str().starts_with("refs/heads/")
        || !head_ref_name.as_str().starts_with("refs/heads/")
    {
        return Err(CreateChangeError::InvalidBranch);
    }
    if base_ref_name == head_ref_name {
        return Err(CreateChangeError::EmptyRevision);
    }
    Ok(())
}

async fn writable_repository(
    transaction: &Transaction<'_>,
    grant_actor_id: Uuid,
    actor_id: Uuid,
    owner: &ActorHandle,
    repository: &RepositoryName,
) -> Result<(Uuid, GitRefName, ActorHandle), CreateChangeError> {
    let row = transaction
        .query_opt(
            "SELECT repository.id, repository.default_ref_name, actor.handle \
             FROM repositories AS repository \
             JOIN actor_repository_paths AS owner ON owner.id = repository.owner_actor_id \
             JOIN repository_permissions AS permission \
               ON permission.repository_id = repository.id AND permission.actor_id = $1 \
             JOIN actors AS actor ON actor.id = $4 \
             WHERE owner.handle = $2 AND repository.name = $3 \
               AND permission.permission = 'write'
             FOR UPDATE OF repository",
            &[
                &grant_actor_id,
                &owner.as_str(),
                &repository.as_str(),
                &actor_id,
            ],
        )
        .await?
        .ok_or(CreateChangeError::PermissionDenied)?;
    let default_ref_name =
        GitRefName::new(row.try_get(1)?).map_err(|_| CreateChangeError::InvalidStoredMetadata)?;
    let author =
        ActorHandle::new(row.try_get(2)?).map_err(|_| CreateChangeError::InvalidStoredMetadata)?;
    Ok((row.try_get(0)?, default_ref_name, author))
}

async fn resolve_revision(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    base_ref_name: &GitRefName,
    head_ref_name: &GitRefName,
) -> Result<(GitObjectId, i64, GitObjectId, i64), CreateChangeError> {
    let row = transaction
        .query_one(
            "SELECT base.object_id, base.generation, head.object_id, head.generation \
             FROM (VALUES (1)) AS singleton(value) \
             LEFT JOIN repository_refs AS base \
               ON base.repository_id = $1 AND base.name = $2 \
             LEFT JOIN repository_refs AS head \
               ON head.repository_id = $1 AND head.name = $3",
            &[
                &repository_id,
                &base_ref_name.as_str(),
                &head_ref_name.as_str(),
            ],
        )
        .await?;
    let base_bytes = row
        .try_get::<_, Option<&[u8]>>(0)?
        .ok_or(CreateChangeError::BaseNotFound)?;
    let base_generation = row
        .try_get::<_, Option<i64>>(1)?
        .ok_or(CreateChangeError::BaseNotFound)?;
    let head_bytes = row
        .try_get::<_, Option<&[u8]>>(2)?
        .ok_or(CreateChangeError::HeadNotFound)?;
    let head_generation = row
        .try_get::<_, Option<i64>>(3)?
        .ok_or(CreateChangeError::HeadNotFound)?;
    Ok((
        decode_object_id(base_bytes)?,
        positive_generation(base_generation)?,
        decode_object_id(head_bytes)?,
        positive_generation(head_generation)?,
    ))
}

async fn insert_issue_links(
    transaction: &Transaction<'_>,
    change_id: Uuid,
    repository_id: Uuid,
    issue_links: &[ChangeIssueLink],
) -> Result<(), CreateChangeError> {
    if issue_links.is_empty() {
        return Ok(());
    }
    let numbers = issue_links
        .iter()
        .map(|link| {
            i64::try_from(link.number().get()).map_err(|_| CreateChangeError::InvalidIssueNumber)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let relations = issue_links
        .iter()
        .map(|link| link.relation().as_str())
        .collect::<Vec<_>>();
    let inserted = transaction
        .execute(
            "INSERT INTO change_issue_links (change_id, issue_id, relation) \
             SELECT $1, issue.id, input.relation \
             FROM UNNEST($3::BIGINT[], $4::TEXT[]) AS input(number, relation) \
             JOIN issues AS issue \
               ON issue.repository_id = $2 AND issue.number = input.number",
            &[&change_id, &repository_id, &numbers, &relations],
        )
        .await?;
    if usize::try_from(inserted).unwrap_or(usize::MAX) != issue_links.len() {
        return Err(CreateChangeError::IssueNotFound);
    }
    Ok(())
}

async fn existing_change(
    transaction: &Transaction<'_>,
    actor_id: Uuid,
    idempotency_key: Uuid,
) -> Result<Option<(ChangeRecord, Option<GitRefName>)>, CreateChangeError> {
    let Some(row) = transaction
        .query_opt(
            "SELECT change.id, change.repository_id, change.number, author.handle, \
             change.title, change.body, \
             FLOOR(EXTRACT(EPOCH FROM change.created_at))::BIGINT, \
             revision.number, revision.base_ref_name, revision.base_commit_id, \
             revision.base_generation, revision.head_ref_name, revision.head_commit_id, \
             revision.head_generation, change.state, change.requested_base_ref_name \
             FROM changes AS change \
             JOIN actors AS author ON author.id = change.author_actor_id \
             JOIN change_revisions AS revision \
               ON revision.change_id = change.id AND revision.number = 1 \
             WHERE change.author_actor_id = $1 AND change.idempotency_key = $2",
            &[&actor_id, &idempotency_key],
        )
        .await?
    else {
        return Ok(None);
    };
    let change_id = row.try_get(0)?;
    let issue_links = load_issue_links(transaction, change_id).await?;
    let dependency_numbers = load_dependency_numbers(transaction, change_id).await?;
    let slices = load_slices(transaction, change_id).await?;
    let slice_parent = load_slice_parent(transaction, change_id).await?;
    let requested_base_ref_name = row
        .try_get::<_, Option<String>>(15)?
        .map(GitRefName::new)
        .transpose()
        .map_err(|_| CreateChangeError::InvalidStoredMetadata)?;
    decode_change(&row, issue_links, dependency_numbers, slices, slice_parent)
        .map(|change| Some((change, requested_base_ref_name)))
}

async fn load_issue_links(
    client: &(impl GenericClient + Sync),
    change_id: Uuid,
) -> Result<Vec<ChangeIssueLink>, CreateChangeError> {
    client
        .query(
            "SELECT issue.number, link.relation \
             FROM change_issue_links AS link \
             JOIN issues AS issue ON issue.id = link.issue_id \
             WHERE link.change_id = $1 ORDER BY issue.number",
            &[&change_id],
        )
        .await?
        .iter()
        .map(decode_issue_link)
        .collect()
}

async fn load_dependency_numbers(
    client: &(impl GenericClient + Sync),
    change_id: Uuid,
) -> Result<Vec<NonZeroU64>, CreateChangeError> {
    client
        .query(
            "SELECT dependency.number FROM change_dependencies AS edge \
             JOIN changes AS dependency ON dependency.id = edge.dependency_change_id \
             WHERE edge.change_id = $1 ORDER BY edge.position",
            &[&change_id],
        )
        .await?
        .iter()
        .map(|row| {
            positive_u64(row.try_get(0)?)?
                .try_into()
                .map_err(|_| CreateChangeError::InvalidStoredMetadata)
        })
        .collect()
}

async fn load_slices(
    client: &(impl GenericClient + Sync),
    parent_change_id: Uuid,
) -> Result<Vec<ChangeSlice>, CreateChangeError> {
    client
        .query(
            "SELECT child.number, slice.kind FROM change_slices AS slice \
             JOIN changes AS child ON child.id = slice.slice_change_id \
             WHERE slice.parent_change_id = $1 ORDER BY child.number",
            &[&parent_change_id],
        )
        .await?
        .iter()
        .map(|row| {
            let number = NonZeroU64::new(positive_u64(row.try_get(0)?)?)
                .ok_or(CreateChangeError::InvalidStoredMetadata)?;
            let kind = ChangeSliceKind::try_from(row.try_get::<_, &str>(1)?)
                .map_err(|_| CreateChangeError::InvalidStoredMetadata)?;
            Ok(ChangeSlice::new(number, kind))
        })
        .collect()
}

async fn load_slice_parent(
    client: &(impl GenericClient + Sync),
    slice_change_id: Uuid,
) -> Result<Option<ChangeSliceParent>, CreateChangeError> {
    let row = client
        .query_opt(
            "SELECT parent.number, slice.kind FROM change_slices AS slice \
             JOIN changes AS parent ON parent.id = slice.parent_change_id \
             WHERE slice.slice_change_id = $1",
            &[&slice_change_id],
        )
        .await?;
    row.map(|row| {
        let number = NonZeroU64::new(positive_u64(row.try_get(0)?)?)
            .ok_or(CreateChangeError::InvalidStoredMetadata)?;
        let kind = ChangeSliceKind::try_from(row.try_get::<_, &str>(1)?)
            .map_err(|_| CreateChangeError::InvalidStoredMetadata)?;
        Ok(ChangeSliceParent::new(number, kind))
    })
    .transpose()
}

fn decode_issue_link(row: &Row) -> Result<ChangeIssueLink, CreateChangeError> {
    let number = positive_u64(row.try_get(0)?)?;
    let number =
        std::num::NonZeroU64::new(number).ok_or(CreateChangeError::InvalidStoredMetadata)?;
    let relation = match row.try_get::<_, &str>(1)? {
        "relates" => ChangeIssueRelation::Relates,
        "closes" => ChangeIssueRelation::Closes,
        _ => return Err(CreateChangeError::InvalidStoredMetadata),
    };
    Ok(ChangeIssueLink::new(number, relation))
}

fn decode_change(
    row: &Row,
    issue_links: Vec<ChangeIssueLink>,
    dependency_numbers: Vec<NonZeroU64>,
    slices: Vec<ChangeSlice>,
    slice_parent: Option<ChangeSliceParent>,
) -> Result<ChangeRecord, CreateChangeError> {
    Ok(ChangeRecord {
        change_id: row.try_get(0)?,
        repository_id: row.try_get(1)?,
        number: positive_u64(row.try_get(2)?)?,
        author: ActorHandle::new(row.try_get(3)?)
            .map_err(|_| CreateChangeError::InvalidStoredMetadata)?,
        content: CollaborationContent::change(row.try_get(4)?, row.try_get(5)?)
            .map_err(|_| CreateChangeError::InvalidStoredMetadata)?,
        state: ChangeState::try_from(row.try_get::<_, &str>(14)?)
            .map_err(|_| CreateChangeError::InvalidStoredMetadata)?,
        created_at_unix_seconds: row.try_get(6)?,
        revision: ChangeRevisionRecord {
            number: positive_u64(row.try_get(7)?)?,
            base_ref_name: GitRefName::new(row.try_get(8)?)
                .map_err(|_| CreateChangeError::InvalidStoredMetadata)?,
            base_commit_id: decode_object_id(row.try_get(9)?)?,
            base_generation: positive_generation(row.try_get(10)?)?,
            head_ref_name: GitRefName::new(row.try_get(11)?)
                .map_err(|_| CreateChangeError::InvalidStoredMetadata)?,
            head_commit_id: decode_object_id(row.try_get(12)?)?,
            head_generation: positive_generation(row.try_get(13)?)?,
        },
        issue_links,
        dependency_numbers,
        slices,
        slice_parent,
    })
}

fn decode_object_id(bytes: &[u8]) -> Result<GitObjectId, CreateChangeError> {
    bytes
        .try_into()
        .map(GitObjectId::from_sha1)
        .map_err(|_| CreateChangeError::InvalidStoredMetadata)
}

fn positive_u64(value: i64) -> Result<u64, CreateChangeError> {
    u64::try_from(value)
        .ok()
        .filter(|value| *value > 0)
        .ok_or(CreateChangeError::InvalidStoredMetadata)
}

fn positive_generation(value: i64) -> Result<i64, CreateChangeError> {
    (value > 0)
        .then_some(value)
        .ok_or(CreateChangeError::InvalidStoredMetadata)
}
