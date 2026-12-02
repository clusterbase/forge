use std::num::{NonZeroU16, NonZeroU32};

use forge_core::{
    ActorHandle, GitObjectId, GitRefName, MAX_REPOSITORY_REFS, MAX_REQUIRED_APPROVALS,
    RepositoryName,
};
use tokio_postgres::{Client, Row};
use uuid::Uuid;

/// One ref from an authoritative published repository snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublishedRef {
    name: GitRefName,
    object_id: GitObjectId,
    generation: i64,
}

/// One published branch with its current protection policy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublishedBranch {
    reference: PublishedRef,
    required_approvals: Option<NonZeroU16>,
}

/// One authoritative, bounded repository ref snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublishedRefSnapshot {
    default_ref_name: GitRefName,
    refs: Vec<PublishedRef>,
}

/// One bounded page of published repository branches.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublishedBranchPage {
    default_ref_name: GitRefName,
    branches: Vec<PublishedBranch>,
    next_after: Option<GitRefName>,
}

impl PublishedBranchPage {
    /// Returns the repository's configured default branch ref.
    #[must_use]
    pub const fn default_ref_name(&self) -> &GitRefName {
        &self.default_ref_name
    }

    /// Returns published branches in ref-name order.
    #[must_use]
    pub fn branches(&self) -> &[PublishedBranch] {
        &self.branches
    }

    /// Returns the exclusive ref-name bound for the next page.
    #[must_use]
    pub const fn next_after(&self) -> Option<&GitRefName> {
        self.next_after.as_ref()
    }
}

impl PublishedRefSnapshot {
    /// Returns the repository's configured default ref name.
    #[must_use]
    pub const fn default_ref_name(&self) -> &GitRefName {
        &self.default_ref_name
    }

    /// Returns all published refs in name order.
    #[must_use]
    pub fn refs(&self) -> &[PublishedRef] {
        &self.refs
    }

    /// Returns the published default ref, if it currently exists.
    #[must_use]
    pub fn head(&self) -> Option<&PublishedRef> {
        self.refs
            .binary_search_by(|reference| {
                reference.name.as_str().cmp(self.default_ref_name.as_str())
            })
            .ok()
            .map(|index| &self.refs[index])
    }
}

impl PublishedRef {
    /// Returns the validated fully qualified ref name.
    #[must_use]
    pub const fn name(&self) -> &GitRefName {
        &self.name
    }

    /// Returns the published object identifier.
    #[must_use]
    pub const fn object_id(&self) -> GitObjectId {
        self.object_id
    }

    /// Returns the publication generation that last moved this ref.
    #[must_use]
    pub const fn generation(&self) -> i64 {
        self.generation
    }
}

impl PublishedBranch {
    /// Returns the validated fully qualified branch name.
    #[must_use]
    pub const fn name(&self) -> &GitRefName {
        self.reference.name()
    }

    /// Returns the published object identifier.
    #[must_use]
    pub const fn object_id(&self) -> GitObjectId {
        self.reference.object_id()
    }

    /// Returns the publication generation that last moved this branch.
    #[must_use]
    pub const fn generation(&self) -> i64 {
        self.reference.generation()
    }

    /// Returns the required approvals when this branch is protected.
    #[must_use]
    pub const fn required_approvals(&self) -> Option<NonZeroU16> {
        self.required_approvals
    }
}

/// Failure to read an authoritative repository ref snapshot.
#[derive(Debug)]
pub enum RepositoryRefError {
    /// `PostgreSQL` rejected the lookup.
    Database(tokio_postgres::Error),
    /// The repository exceeds the fixed snapshot bound.
    LimitExceeded {
        /// Smallest observed ref count beyond the limit.
        actual: usize,
        /// Largest accepted ref count.
        maximum: usize,
    },
    /// Durable catalog data violates Forge's domain invariants.
    InvalidCatalog,
}

impl std::fmt::Display for RepositoryRefError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Database(error) => error.fmt(formatter),
            Self::LimitExceeded { actual, maximum } => {
                write!(
                    formatter,
                    "repository has at least {actual} refs; maximum is {maximum}"
                )
            }
            Self::InvalidCatalog => formatter.write_str("repository ref catalog is invalid"),
        }
    }
}

impl std::error::Error for RepositoryRefError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            Self::LimitExceeded { .. } | Self::InvalidCatalog => None,
        }
    }
}

impl From<tokio_postgres::Error> for RepositoryRefError {
    fn from(error: tokio_postgres::Error) -> Self {
        Self::Database(error)
    }
}

/// Reads one repository's default ref and published refs in a single bounded snapshot.
///
/// # Errors
///
/// Returns a database error, rejects invalid durable catalog data, or rejects
/// a repository beyond the fixed ref-count bound.
pub async fn load_published_ref_snapshot(
    client: &Client,
    repository_id: Uuid,
) -> Result<Option<PublishedRefSnapshot>, RepositoryRefError> {
    let query_limit = i64::try_from(MAX_REPOSITORY_REFS + 1).unwrap_or(i64::MAX);
    let rows = client
        .query(
            "SELECT repositories.default_ref_name, repository_refs.name, \
                    repository_refs.object_id, repository_refs.generation \
             FROM repositories \
             LEFT JOIN repository_refs \
               ON repository_refs.repository_id = repositories.id \
             WHERE repositories.id = $1 \
             ORDER BY repository_refs.name \
             LIMIT $2",
            &[&repository_id, &query_limit],
        )
        .await?;
    let Some(first) = rows.first() else {
        return Ok(None);
    };
    let default_ref_name = GitRefName::new(first.try_get::<_, &str>(0)?.to_owned())
        .map_err(|_| RepositoryRefError::InvalidCatalog)?;
    let mut refs = Vec::with_capacity(rows.len());
    for row in rows {
        let name = row.try_get::<_, Option<&str>>(1)?;
        let object_id = row.try_get::<_, Option<&[u8]>>(2)?;
        let generation = row.try_get::<_, Option<i64>>(3)?;
        match (name, object_id, generation) {
            (Some(name), Some(object_id), Some(generation)) => {
                refs.push(decode_ref(name, object_id, generation)?);
            }
            (None, None, None) => {}
            _ => return Err(RepositoryRefError::InvalidCatalog),
        }
    }
    if refs.len() > MAX_REPOSITORY_REFS {
        return Err(RepositoryRefError::LimitExceeded {
            actual: refs.len(),
            maximum: MAX_REPOSITORY_REFS,
        });
    }
    Ok(Some(PublishedRefSnapshot {
        default_ref_name,
        refs,
    }))
}

/// Lists one bounded page of branches from a repository readable by an actor.
///
/// Unknown and unreadable repositories both return `None`.
///
/// # Errors
///
/// Returns a database error or rejects invalid durable catalog data.
pub async fn list_accessible_published_branches(
    client: &Client,
    actor_id: Uuid,
    owner: &ActorHandle,
    repository: &RepositoryName,
    after: Option<&GitRefName>,
    page_size: NonZeroU32,
) -> Result<Option<PublishedBranchPage>, RepositoryRefError> {
    let after = after.map(GitRefName::as_str);
    let query_limit = i64::from(page_size.get()) + 1;
    let rows = client
        .query(
            "WITH readable_repository AS (\
                 SELECT repository.id, repository.default_ref_name \
                 FROM repository_permissions AS permission \
                 JOIN repositories AS repository ON repository.id = permission.repository_id \
                 JOIN actor_repository_paths AS owner ON owner.id = repository.owner_actor_id \
                 WHERE permission.actor_id = $1 AND owner.handle = $2 \
                   AND repository.name = $3\
             ) \
             SELECT repository.default_ref_name, branch.name, branch.object_id, \
                    branch.generation, branch.required_approvals \
             FROM readable_repository AS repository \
             LEFT JOIN LATERAL (\
                 SELECT reference.name, reference.object_id, reference.generation, \
                        policy.required_approvals \
                 FROM repository_refs AS reference \
                 LEFT JOIN protected_refs AS policy \
                   ON policy.repository_id = reference.repository_id \
                  AND policy.ref_name = reference.name \
                 WHERE reference.repository_id = repository.id \
                   AND reference.name LIKE 'refs/heads/%' \
                   AND ($4::TEXT IS NULL OR reference.name COLLATE \"C\" > $4) \
                 ORDER BY reference.name COLLATE \"C\" LIMIT $5\
             ) AS branch ON TRUE \
             ORDER BY branch.name COLLATE \"C\"",
            &[
                &actor_id,
                &owner.as_str(),
                &repository.as_str(),
                &after,
                &query_limit,
            ],
        )
        .await?;
    let Some(first) = rows.first() else {
        return Ok(None);
    };
    let default_ref_name = GitRefName::new(first.try_get::<_, &str>(0)?.to_owned())
        .map_err(|_| RepositoryRefError::InvalidCatalog)?;
    let mut branches = Vec::with_capacity(rows.len());
    for row in rows {
        if let Some(branch) = decode_optional_branch(&row)? {
            branches.push(branch);
        }
    }
    let has_more = branches.len() > page_size.get() as usize;
    branches.truncate(page_size.get() as usize);
    let next_after = if has_more {
        Some(
            branches
                .last()
                .ok_or(RepositoryRefError::InvalidCatalog)?
                .name()
                .clone(),
        )
    } else {
        None
    };
    Ok(Some(PublishedBranchPage {
        default_ref_name,
        branches,
        next_after,
    }))
}

fn decode_optional_branch(row: &Row) -> Result<Option<PublishedBranch>, RepositoryRefError> {
    let name = row.try_get::<_, Option<&str>>(1)?;
    let object_id = row.try_get::<_, Option<&[u8]>>(2)?;
    let generation = row.try_get::<_, Option<i64>>(3)?;
    let required_approvals = row.try_get::<_, Option<i16>>(4)?;
    match (name, object_id, generation) {
        (Some(name), Some(object_id), Some(generation)) => {
            decode_branch(name, object_id, generation, required_approvals).map(Some)
        }
        (None, None, None) if required_approvals.is_none() => Ok(None),
        _ => Err(RepositoryRefError::InvalidCatalog),
    }
}

/// Reads one exact published ref without materializing the repository snapshot.
///
/// # Errors
///
/// Returns a database error or rejects invalid durable catalog data.
pub async fn find_published_ref(
    client: &Client,
    repository_id: Uuid,
    name: &GitRefName,
) -> Result<Option<PublishedRef>, RepositoryRefError> {
    client
        .query_opt(
            "SELECT name, object_id, generation \
             FROM repository_refs \
             WHERE repository_id = $1 AND name = $2",
            &[&repository_id, &name.as_str()],
        )
        .await?
        .map(|row| decode_ref(row.try_get(0)?, row.try_get(1)?, row.try_get(2)?))
        .transpose()
}

/// Verifies one ref head recorded at an exact publication generation.
///
/// # Errors
///
/// Returns a database error or rejects invalid durable catalog data.
pub async fn find_published_ref_at_generation(
    client: &Client,
    repository_id: Uuid,
    name: &GitRefName,
    generation: i64,
) -> Result<Option<PublishedRef>, RepositoryRefError> {
    let row = client
        .query_opt(
            "SELECT result.name, result.new_object_id, receipt.generation \
             FROM publication_receipts AS receipt \
             JOIN publication_receipt_refs AS result \
               ON result.repository_id = receipt.repository_id \
              AND result.publication_attempt_id = receipt.publication_attempt_id \
             WHERE receipt.repository_id = $1 AND result.name = $2 \
               AND receipt.generation = $3",
            &[&repository_id, &name.as_str(), &generation],
        )
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let name: &str = row.try_get(0)?;
    let object_id: Option<&[u8]> = row.try_get(1)?;
    let generation: i64 = row.try_get(2)?;
    object_id
        .map(|object_id| decode_ref(name, object_id, generation))
        .transpose()
}

fn decode_ref(
    name: &str,
    object_id: &[u8],
    generation: i64,
) -> Result<PublishedRef, RepositoryRefError> {
    let object_id = object_id
        .try_into()
        .map_err(|_| RepositoryRefError::InvalidCatalog)?;
    Ok(PublishedRef {
        name: GitRefName::new(name.to_owned()).map_err(|_| RepositoryRefError::InvalidCatalog)?,
        object_id: GitObjectId::from_sha1(object_id),
        generation,
    })
}

fn decode_branch(
    name: &str,
    object_id: &[u8],
    generation: i64,
    required_approvals: Option<i16>,
) -> Result<PublishedBranch, RepositoryRefError> {
    let required_approvals = required_approvals
        .map(|approvals| {
            u16::try_from(approvals)
                .ok()
                .and_then(NonZeroU16::new)
                .filter(|approvals| approvals.get() <= MAX_REQUIRED_APPROVALS)
                .ok_or(RepositoryRefError::InvalidCatalog)
        })
        .transpose()?;
    Ok(PublishedBranch {
        reference: decode_ref(name, object_id, generation)?,
        required_approvals,
    })
}
