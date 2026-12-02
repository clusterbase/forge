use std::{error::Error as StdError, fmt, num::NonZeroU32};

use forge_core::{ActorHandle, GitObjectId, GitRefName, RepositoryName, RepositoryPermission};
use tokio_postgres::{Client, Row};
use uuid::Uuid;

/// Current published head of one repository's default ref.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RepositoryDefaultHead {
    object_id: GitObjectId,
    generation: i64,
}

impl RepositoryDefaultHead {
    /// Returns the exact commit published at the default ref.
    #[must_use]
    pub const fn object_id(self) -> GitObjectId {
        self.object_id
    }

    /// Returns the publication generation that last moved the default ref.
    #[must_use]
    pub const fn generation(self) -> i64 {
        self.generation
    }
}

/// One repository visible to an authenticated actor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AccessibleRepository {
    repository_id: Uuid,
    owner: ActorHandle,
    name: RepositoryName,
    default_ref_name: GitRefName,
    permission: RepositoryPermission,
    default_head: Option<RepositoryDefaultHead>,
}

impl AccessibleRepository {
    /// Returns the repository's durable identifier.
    #[must_use]
    pub const fn repository_id(&self) -> Uuid {
        self.repository_id
    }

    /// Returns the canonical repository-owner handle.
    #[must_use]
    pub const fn owner(&self) -> &ActorHandle {
        &self.owner
    }

    /// Returns the canonical repository name.
    #[must_use]
    pub const fn name(&self) -> &RepositoryName {
        &self.name
    }

    /// Returns the repository's canonical default ref.
    #[must_use]
    pub const fn default_ref_name(&self) -> &GitRefName {
        &self.default_ref_name
    }

    /// Returns the caller's effective repository permission.
    #[must_use]
    pub const fn permission(&self) -> RepositoryPermission {
        self.permission
    }

    /// Returns the published default-ref head, or `None` for an empty repository.
    #[must_use]
    pub const fn default_head(&self) -> Option<RepositoryDefaultHead> {
        self.default_head
    }
}

/// Stable keyset cursor for repository discovery.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RepositoryListCursor {
    owner: ActorHandle,
    name: RepositoryName,
    repository_id: Uuid,
}

impl RepositoryListCursor {
    /// Constructs a validated repository-list cursor.
    #[must_use]
    pub const fn new(owner: ActorHandle, name: RepositoryName, repository_id: Uuid) -> Self {
        Self {
            owner,
            name,
            repository_id,
        }
    }

    /// Returns the cursor owner component.
    #[must_use]
    pub const fn owner(&self) -> &ActorHandle {
        &self.owner
    }

    /// Returns the cursor repository-name component.
    #[must_use]
    pub const fn name(&self) -> &RepositoryName {
        &self.name
    }

    /// Returns the cursor repository identifier.
    #[must_use]
    pub const fn repository_id(&self) -> Uuid {
        self.repository_id
    }
}

/// One bounded page of repositories visible to an actor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AccessibleRepositoryPage {
    repositories: Vec<AccessibleRepository>,
    next_cursor: Option<RepositoryListCursor>,
}

impl AccessibleRepositoryPage {
    /// Returns the ordered repositories in this page.
    #[must_use]
    pub fn repositories(&self) -> &[AccessibleRepository] {
        &self.repositories
    }

    /// Returns the next-page cursor when more repositories are available.
    #[must_use]
    pub const fn next_cursor(&self) -> Option<&RepositoryListCursor> {
        self.next_cursor.as_ref()
    }
}

/// Failure to read repository discovery state.
#[derive(Debug)]
pub enum RepositoryListingError {
    /// Stored repository metadata violates Forge's domain invariants.
    InvalidStoredMetadata,
    /// `PostgreSQL` rejected the operation.
    Database(tokio_postgres::Error),
}

impl fmt::Display for RepositoryListingError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidStoredMetadata => {
                formatter.write_str("stored repository metadata is invalid")
            }
            Self::Database(error) => error.fmt(formatter),
        }
    }
}

impl StdError for RepositoryListingError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::InvalidStoredMetadata => None,
            Self::Database(error) => Some(error),
        }
    }
}

impl From<tokio_postgres::Error> for RepositoryListingError {
    fn from(error: tokio_postgres::Error) -> Self {
        Self::Database(error)
    }
}

/// Lists one bounded, stable page of repositories readable by an actor.
///
/// # Errors
///
/// Returns a data-integrity error for invalid stored metadata or the database
/// error that prevented the read.
pub async fn list_accessible_repositories(
    client: &Client,
    actor_id: Uuid,
    after: Option<&RepositoryListCursor>,
    page_size: NonZeroU32,
) -> Result<AccessibleRepositoryPage, RepositoryListingError> {
    list_member_repositories(client, Some(actor_id), &[], after, page_size).await
}

/// Lists personal grants and the namespaces authorized by a current membership check.
///
/// # Errors
/// Returns a storage error or invalid persisted repository metadata.
pub async fn list_member_repositories(
    client: &Client,
    actor_id: Option<Uuid>,
    organizations: &[Uuid],
    after: Option<&RepositoryListCursor>,
    page_size: NonZeroU32,
) -> Result<AccessibleRepositoryPage, RepositoryListingError> {
    let after_owner = after.map(|cursor| cursor.owner.as_str());
    let after_name = after.map(|cursor| cursor.name.as_str());
    let after_repository_id = after.map(|cursor| cursor.repository_id);
    let query_limit = i64::from(page_size.get()) + 1;
    let rows = client
        .query(
            "SELECT repository.id, owner.handle, repository.name, \
                    repository.default_ref_name, permission.permission, \
                    default_ref.object_id, default_ref.generation \
             FROM repository_permissions AS permission \
             JOIN repositories AS repository ON repository.id = permission.repository_id \
             JOIN actors AS owner ON owner.id = repository.owner_actor_id \
             LEFT JOIN repository_refs AS default_ref \
               ON default_ref.repository_id = repository.id \
              AND default_ref.name = repository.default_ref_name \
             WHERE (permission.actor_id = $1 OR permission.actor_id IN (SELECT owner_actor_id FROM organization_namespaces WHERE organization_id=ANY($6))) \
               AND (\
                    $2::TEXT IS NULL \
                    OR (owner.handle, repository.name, repository.id) \
                       > ($2::TEXT, $3::TEXT, $4::UUID)\
               ) \
             ORDER BY owner.handle, repository.name, repository.id \
             LIMIT $5",
            &[
                &actor_id,
                &after_owner,
                &after_name,
                &after_repository_id,
                &query_limit,
                &organizations,
            ],
        )
        .await?;
    let mut repositories = rows
        .iter()
        .map(parse_repository)
        .collect::<Result<Vec<_>, _>>()?;
    let has_more = repositories.len() > page_size.get() as usize;
    repositories.truncate(page_size.get() as usize);
    let next_cursor = if has_more {
        let last = repositories
            .last()
            .ok_or(RepositoryListingError::InvalidStoredMetadata)?;
        Some(RepositoryListCursor::new(
            last.owner.clone(),
            last.name.clone(),
            last.repository_id,
        ))
    } else {
        None
    };
    Ok(AccessibleRepositoryPage {
        repositories,
        next_cursor,
    })
}

/// Resolves one owner/name repository when the actor may read it.
///
/// Unknown and unreadable repositories both return `None` so callers do not
/// expose repository existence across authorization boundaries.
///
/// # Errors
///
/// Returns a data-integrity error for invalid stored metadata or the database
/// error that prevented the read.
pub async fn find_accessible_repository(
    client: &Client,
    actor_id: Uuid,
    owner: &ActorHandle,
    name: &RepositoryName,
) -> Result<Option<AccessibleRepository>, RepositoryListingError> {
    client
        .query_opt(
            "SELECT repository.id, owner.handle, repository.name, \
                    repository.default_ref_name, permission.permission, \
                    default_ref.object_id, default_ref.generation \
             FROM repository_permissions AS permission \
             JOIN repositories AS repository ON repository.id = permission.repository_id \
             JOIN actor_repository_paths AS owner ON owner.id = repository.owner_actor_id \
             LEFT JOIN repository_refs AS default_ref \
               ON default_ref.repository_id = repository.id \
              AND default_ref.name = repository.default_ref_name \
             WHERE permission.actor_id = $1 \
               AND owner.handle = $2 \
               AND repository.name = $3",
            &[&actor_id, &owner.as_str(), &name.as_str()],
        )
        .await?
        .as_ref()
        .map(parse_repository)
        .transpose()
}

fn parse_repository(row: &Row) -> Result<AccessibleRepository, RepositoryListingError> {
    let object_id: Option<Vec<u8>> = row.try_get(5)?;
    let generation: Option<i64> = row.try_get(6)?;
    let default_head = match (object_id, generation) {
        (Some(object_id), Some(generation)) => {
            let object_id = object_id
                .try_into()
                .map_err(|_| RepositoryListingError::InvalidStoredMetadata)?;
            Some(RepositoryDefaultHead {
                object_id: GitObjectId::from_sha1(object_id),
                generation,
            })
        }
        (None, None) => None,
        (Some(_), None) | (None, Some(_)) => {
            return Err(RepositoryListingError::InvalidStoredMetadata);
        }
    };
    Ok(AccessibleRepository {
        repository_id: row.try_get(0)?,
        owner: ActorHandle::new(row.try_get(1)?)
            .map_err(|_| RepositoryListingError::InvalidStoredMetadata)?,
        name: RepositoryName::new(row.try_get(2)?)
            .map_err(|_| RepositoryListingError::InvalidStoredMetadata)?,
        default_ref_name: GitRefName::new(row.try_get(3)?)
            .map_err(|_| RepositoryListingError::InvalidStoredMetadata)?,
        permission: match row.try_get(4)? {
            "read" => RepositoryPermission::Read,
            "write" => RepositoryPermission::Write,
            _ => return Err(RepositoryListingError::InvalidStoredMetadata),
        },
        default_head,
    })
}
