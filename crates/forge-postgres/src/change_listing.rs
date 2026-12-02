use std::num::{NonZeroU32, NonZeroU64};

use forge_core::{ActorHandle, CollaborationContent, GitRefName, RepositoryName};
use tokio_postgres::{Client, Row};
use uuid::Uuid;

/// Lightweight metadata for one repository change.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChangeSummaryRecord {
    change_id: Uuid,
    repository_id: Uuid,
    number: u64,
    author: ActorHandle,
    title: String,
    base_ref_name: GitRefName,
    head_ref_name: GitRefName,
    created_at_unix_seconds: i64,
}

/// One stable page of repository changes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChangeSummaryPage {
    changes: Vec<ChangeSummaryRecord>,
    next_before: Option<NonZeroU64>,
}

impl ChangeSummaryRecord {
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

    /// Returns the title.
    #[must_use]
    pub fn title(&self) -> &str {
        &self.title
    }

    /// Returns the current revision's base branch.
    #[must_use]
    pub const fn base_ref_name(&self) -> &GitRefName {
        &self.base_ref_name
    }

    /// Returns the current revision's head branch.
    #[must_use]
    pub const fn head_ref_name(&self) -> &GitRefName {
        &self.head_ref_name
    }

    /// Returns creation time as Unix seconds.
    #[must_use]
    pub const fn created_at_unix_seconds(&self) -> i64 {
        self.created_at_unix_seconds
    }
}

impl ChangeSummaryPage {
    /// Returns newest-to-oldest change summaries.
    #[must_use]
    pub fn changes(&self) -> &[ChangeSummaryRecord] {
        &self.changes
    }

    /// Returns the exclusive upper number bound for the next page.
    #[must_use]
    pub const fn next_before(&self) -> Option<NonZeroU64> {
        self.next_before
    }
}

/// Failure to list readable repository changes.
#[derive(Debug, thiserror::Error)]
pub enum ListChangesError {
    /// The actor lacks repository read access.
    #[error("repository read access is required")]
    PermissionDenied,
    /// The page cursor exceeded the durable numeric range.
    #[error("change page token exceeds the supported range")]
    InvalidCursor,
    /// Stored metadata violates domain invariants.
    #[error("stored change metadata is invalid")]
    InvalidStoredMetadata,
    /// `PostgreSQL` rejected the operation.
    #[error(transparent)]
    Database(#[from] tokio_postgres::Error),
}

/// Lists one stable newest-to-oldest page of changes in a readable repository.
///
/// # Errors
///
/// Requires repository read access and valid stored change metadata.
pub async fn list_changes(
    client: &Client,
    actor_id: Uuid,
    owner: &ActorHandle,
    repository: &RepositoryName,
    limit: NonZeroU32,
    before: Option<NonZeroU64>,
) -> Result<ChangeSummaryPage, ListChangesError> {
    let before = before
        .map(|number| i64::try_from(number.get()))
        .transpose()
        .map_err(|_| ListChangesError::InvalidCursor)?;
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
             SELECT repository.id, candidate.id, candidate.number, author.handle, \
               candidate.title, revision.base_ref_name, revision.head_ref_name, \
               FLOOR(EXTRACT(EPOCH FROM candidate.created_at))::BIGINT \
             FROM readable_repository AS repository \
             LEFT JOIN LATERAL (\
                 SELECT id, number, author_actor_id, title, created_at \
                 FROM changes \
                 WHERE repository_id = repository.id \
                   AND ($5::BIGINT IS NULL OR number < $5) \
                 ORDER BY number DESC LIMIT $4\
             ) AS candidate ON TRUE \
             LEFT JOIN actors AS author ON author.id = candidate.author_actor_id \
             LEFT JOIN LATERAL (\
                 SELECT base_ref_name, head_ref_name \
                 FROM change_revisions WHERE change_id = candidate.id \
                 ORDER BY number DESC LIMIT 1\
             ) AS revision ON TRUE \
             ORDER BY candidate.number DESC",
            &[
                &actor_id,
                &owner.as_str(),
                &repository.as_str(),
                &fetch_limit,
                &before,
            ],
        )
        .await?;
    if rows.is_empty() {
        return Err(ListChangesError::PermissionDenied);
    }
    let mut changes = rows
        .iter()
        .filter_map(|row| match row.try_get::<_, Option<Uuid>>(1) {
            Ok(Some(_)) => Some(decode_summary(row)),
            Ok(None) => None,
            Err(error) => Some(Err(ListChangesError::Database(error))),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let has_more = changes.len() > usize::try_from(limit.get()).unwrap_or(usize::MAX);
    if has_more {
        changes.pop();
    }
    let next_before = if has_more {
        changes
            .last()
            .and_then(|change| NonZeroU64::new(change.number))
    } else {
        None
    };
    Ok(ChangeSummaryPage {
        changes,
        next_before,
    })
}

fn decode_summary(row: &Row) -> Result<ChangeSummaryRecord, ListChangesError> {
    let title = CollaborationContent::change(row.try_get(4)?, String::new())
        .map_err(|_| ListChangesError::InvalidStoredMetadata)?;
    Ok(ChangeSummaryRecord {
        repository_id: row.try_get(0)?,
        change_id: row.try_get(1)?,
        number: positive_u64(row.try_get(2)?)?,
        author: ActorHandle::new(row.try_get(3)?)
            .map_err(|_| ListChangesError::InvalidStoredMetadata)?,
        title: title.title().to_owned(),
        base_ref_name: GitRefName::new(row.try_get(5)?)
            .map_err(|_| ListChangesError::InvalidStoredMetadata)?,
        head_ref_name: GitRefName::new(row.try_get(6)?)
            .map_err(|_| ListChangesError::InvalidStoredMetadata)?,
        created_at_unix_seconds: row.try_get(7)?,
    })
}

fn positive_u64(value: i64) -> Result<u64, ListChangesError> {
    u64::try_from(value)
        .ok()
        .filter(|value| *value > 0)
        .ok_or(ListChangesError::InvalidStoredMetadata)
}
