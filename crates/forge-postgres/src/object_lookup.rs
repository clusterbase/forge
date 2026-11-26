use std::{error::Error as StdError, fmt};

use forge_core::{
    GitObjectId, GitObjectKind, MAX_EXTERNAL_GRAPH_REFERENCES, MAX_GIT_OBJECT_BYTES,
    MAX_SEGMENT_BYTES, SEGMENT_FORMAT_VERSION,
};
use tokio_postgres::{Client, Error, Row};
use uuid::Uuid;

use crate::publication::MAX_OBJECT_KEY_BYTES;

/// Authoritative catalog location of one published Git object.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublishedObjectLocation {
    object_key: String,
    segment_length: u64,
    byte_offset: u64,
    byte_length: u64,
    kind: GitObjectKind,
}

impl PublishedObjectLocation {
    /// Returns the immutable segment's repository-scoped object-store key.
    #[must_use]
    pub fn object_key(&self) -> &str {
        &self.object_key
    }

    /// Returns the complete immutable segment length.
    #[must_use]
    pub const fn segment_length(&self) -> u64 {
        self.segment_length
    }

    /// Returns the absolute object-body offset within the segment.
    #[must_use]
    pub const fn byte_offset(&self) -> u64 {
        self.byte_offset
    }

    /// Returns the raw object-body length.
    #[must_use]
    pub const fn byte_length(&self) -> u64 {
        self.byte_length
    }

    /// Returns the validated Git object kind.
    #[must_use]
    pub const fn kind(&self) -> GitObjectKind {
        self.kind
    }
}

/// Failure to resolve an authoritative published-object location.
#[derive(Debug)]
pub enum ObjectLookupError {
    /// `PostgreSQL` rejected the catalog lookup.
    Database(Error),
    /// The stored catalog row violates Forge's bounded representation.
    InvalidCatalog,
    /// A bulk lookup exceeded the publication dependency budget.
    LookupLimitExceeded {
        /// Requested object count.
        actual: usize,
        /// Maximum accepted object count.
        maximum: usize,
    },
}

impl fmt::Display for ObjectLookupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(error) => error.fmt(formatter),
            Self::InvalidCatalog => formatter.write_str("invalid published-object catalog row"),
            Self::LookupLimitExceeded { actual, maximum } => {
                write!(
                    formatter,
                    "object lookup count {actual} exceeds maximum {maximum}"
                )
            }
        }
    }
}

impl StdError for ObjectLookupError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            Self::InvalidCatalog | Self::LookupLimitExceeded { .. } => None,
        }
    }
}

impl From<Error> for ObjectLookupError {
    fn from(error: Error) -> Self {
        Self::Database(error)
    }
}

/// Resolves one repository-scoped object through the committed publication catalog.
///
/// Callers must establish authorization and reachability before exposing the
/// result. This lookup proves durable publication, not caller visibility.
///
/// # Errors
///
/// Returns an error when `PostgreSQL` rejects the query or a catalog value
/// cannot satisfy Forge's bounded representation.
pub async fn find_published_object(
    client: &Client,
    repository_id: Uuid,
    object_id: GitObjectId,
) -> Result<Option<PublishedObjectLocation>, ObjectLookupError> {
    let row = client
        .query_opt(
            "SELECT s.object_key, s.format_version, s.byte_length AS segment_length, \
                    ol.byte_offset, ol.byte_length AS object_byte_length, ol.object_kind \
             FROM object_locations AS ol \
             JOIN segments AS s \
               ON s.repository_id = ol.repository_id AND s.id = ol.segment_id \
             JOIN publication_generations AS generation \
               ON generation.repository_id = s.repository_id \
              AND generation.generation = s.generation \
              AND generation.publication_attempt_id = s.publication_attempt_id \
             WHERE ol.repository_id = $1 \
               AND ol.object_format = 'sha1' \
               AND ol.object_id = $2",
            &[&repository_id, &object_id.as_bytes().as_slice()],
        )
        .await?;
    row.map(|row| parse_location(&row)).transpose()
}

/// Resolves a bounded set of repository-scoped published-object locations.
///
/// # Errors
///
/// Returns an error when the lookup exceeds the fixed dependency budget,
/// `PostgreSQL` rejects the query, or a catalog row is invalid.
pub async fn find_published_objects(
    client: &Client,
    repository_id: Uuid,
    object_ids: &[GitObjectId],
) -> Result<Vec<(GitObjectId, PublishedObjectLocation)>, ObjectLookupError> {
    validate_lookup_count(object_ids)?;
    let object_ids = object_ids
        .iter()
        .map(|id| id.as_bytes().as_slice())
        .collect::<Vec<_>>();
    let rows = client
        .query(
            "SELECT ol.object_id, s.object_key, s.format_version, \
                    s.byte_length AS segment_length, ol.byte_offset, \
                    ol.byte_length AS object_byte_length, ol.object_kind \
             FROM object_locations AS ol \
             JOIN segments AS s \
               ON s.repository_id = ol.repository_id AND s.id = ol.segment_id \
             JOIN publication_generations AS generation \
               ON generation.repository_id = s.repository_id \
              AND generation.generation = s.generation \
              AND generation.publication_attempt_id = s.publication_attempt_id \
             WHERE ol.repository_id = $1 \
               AND ol.object_format = 'sha1' \
               AND ol.object_id = ANY($2::bytea[])",
            &[&repository_id, &object_ids],
        )
        .await?;
    rows.into_iter()
        .map(|row| {
            let bytes: &[u8] = row.try_get(0)?;
            let digest = bytes
                .try_into()
                .map_err(|_| ObjectLookupError::InvalidCatalog)?;
            Ok((GitObjectId::from_sha1(digest), parse_location(&row)?))
        })
        .collect()
}

/// Resolves the kinds of a bounded set of repository-scoped published objects.
///
/// # Errors
///
/// Returns an error when the lookup exceeds the fixed dependency budget,
/// `PostgreSQL` rejects the query, or a catalog object ID or kind is invalid.
pub async fn find_published_object_kinds(
    client: &Client,
    repository_id: Uuid,
    object_ids: &[GitObjectId],
) -> Result<Vec<(GitObjectId, GitObjectKind)>, ObjectLookupError> {
    validate_lookup_count(object_ids)?;
    let object_ids = object_ids
        .iter()
        .map(|id| id.as_bytes().as_slice())
        .collect::<Vec<_>>();
    let rows = client
        .query(
            "SELECT ol.object_id, ol.object_kind \
             FROM object_locations AS ol \
             JOIN segments AS s \
               ON s.repository_id = ol.repository_id AND s.id = ol.segment_id \
             JOIN publication_generations AS generation \
               ON generation.repository_id = s.repository_id \
              AND generation.generation = s.generation \
              AND generation.publication_attempt_id = s.publication_attempt_id \
             WHERE ol.repository_id = $1 \
               AND ol.object_format = 'sha1' \
               AND ol.object_id = ANY($2::bytea[])",
            &[&repository_id, &object_ids],
        )
        .await?;
    rows.into_iter()
        .map(|row| {
            let bytes: &[u8] = row.try_get(0)?;
            let digest = bytes
                .try_into()
                .map_err(|_| ObjectLookupError::InvalidCatalog)?;
            Ok((GitObjectId::from_sha1(digest), parse_kind(row.try_get(1)?)?))
        })
        .collect()
}

const fn validate_lookup_count(object_ids: &[GitObjectId]) -> Result<(), ObjectLookupError> {
    if object_ids.len() > MAX_EXTERNAL_GRAPH_REFERENCES {
        return Err(ObjectLookupError::LookupLimitExceeded {
            actual: object_ids.len(),
            maximum: MAX_EXTERNAL_GRAPH_REFERENCES,
        });
    }
    Ok(())
}

fn parse_location(row: &Row) -> Result<PublishedObjectLocation, ObjectLookupError> {
    let object_key: String = row.try_get("object_key")?;
    let format_version = u16::try_from(row.try_get::<_, i32>("format_version")?)
        .map_err(|_| ObjectLookupError::InvalidCatalog)?;
    let segment_length = u64::try_from(row.try_get::<_, i64>("segment_length")?)
        .map_err(|_| ObjectLookupError::InvalidCatalog)?;
    let byte_offset = u64::try_from(row.try_get::<_, i64>("byte_offset")?)
        .map_err(|_| ObjectLookupError::InvalidCatalog)?;
    let byte_length = u64::try_from(row.try_get::<_, i64>("object_byte_length")?)
        .map_err(|_| ObjectLookupError::InvalidCatalog)?;
    let kind = parse_kind(row.try_get("object_kind")?)?;
    validate_catalog(
        &object_key,
        format_version,
        segment_length,
        byte_offset,
        byte_length,
    )?;
    Ok(PublishedObjectLocation {
        object_key,
        segment_length,
        byte_offset,
        byte_length,
        kind,
    })
}

fn validate_catalog(
    object_key: &str,
    format_version: u16,
    segment_length: u64,
    byte_offset: u64,
    byte_length: u64,
) -> Result<(), ObjectLookupError> {
    let key_length = u64::try_from(object_key.len()).unwrap_or(u64::MAX);
    let valid = !object_key.is_empty()
        && key_length <= MAX_OBJECT_KEY_BYTES
        && format_version == SEGMENT_FORMAT_VERSION
        && (1..=MAX_SEGMENT_BYTES).contains(&segment_length)
        && byte_length <= MAX_GIT_OBJECT_BYTES
        && byte_offset
            .checked_add(byte_length)
            .is_some_and(|end| end <= segment_length);
    if !valid {
        return Err(ObjectLookupError::InvalidCatalog);
    }
    Ok(())
}

fn parse_kind(kind: &str) -> Result<GitObjectKind, ObjectLookupError> {
    match kind {
        "blob" => Ok(GitObjectKind::Blob),
        "tree" => Ok(GitObjectKind::Tree),
        "commit" => Ok(GitObjectKind::Commit),
        "tag" => Ok(GitObjectKind::Tag),
        _ => Err(ObjectLookupError::InvalidCatalog),
    }
}
