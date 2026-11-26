use std::{collections::HashMap, error::Error as StdError, fmt};

use forge_core::{
    GitObjectId, GitObjectKind, GitRefName, MAX_ATOMIC_REF_UPDATES, MAX_GIT_OBJECT_BYTES,
    MAX_SEGMENT_BYTES, MAX_SEGMENT_OBJECTS, SEGMENT_FORMAT_VERSION,
};
use tokio_postgres::{Client, Error, Transaction};
use uuid::Uuid;

mod landing;
pub(crate) use landing::catalog_landing_segment;
use landing::object_key_belongs_to_attempt;

use crate::audit_history::{AcceptedRepositoryAudit, record_accepted_audit_event};
use crate::change_revisions::append_change_revisions;
use crate::publication_audit;
use crate::publication_receipt::record_publication_receipt;

/// Maximum UTF-8 byte length accepted for one object-store key.
pub const MAX_OBJECT_KEY_BYTES: u64 = 1_024;

/// Durable location of one object within a segment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ObjectPublication {
    /// SHA-1 object identifier validated before publication.
    pub id: GitObjectId,
    /// Absolute byte offset within the segment.
    pub byte_offset: u64,
    /// Raw Git object body length.
    pub byte_length: u64,
    /// Validated Git object kind.
    pub kind: GitObjectKind,
}

/// Metadata for one immutable segment already durable in object storage.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublishSegment {
    /// Segment identifier.
    pub id: Uuid,
    /// Repository-scoped immutable object-store key.
    pub object_key: String,
    /// Segment format version.
    pub format_version: u16,
    /// Complete encoded segment length.
    pub byte_length: u64,
    /// Application SHA-256 checksum.
    pub checksum: [u8; 32],
    /// Objects discoverable through this segment.
    pub objects: Vec<ObjectPublication>,
}

/// One ref update within an atomic publication.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublishRefUpdate {
    /// Fully qualified ref name.
    pub ref_name: GitRefName,
    /// Expected current object ID, or `None` when creating the ref.
    pub expected_object_id: Option<GitObjectId>,
    /// New published object ID, or `None` when deleting the ref.
    pub new_object_id: Option<GitObjectId>,
}

/// One atomic publication command for a repository generation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublishBatch {
    /// Repository receiving the publication.
    pub repository_id: Uuid,
    /// Active publication attempt protecting the uploaded segment.
    pub attempt_id: Uuid,
    /// Authenticated Git actor receiving a durable receipt, when requested.
    pub receipt_actor_id: Option<Uuid>,
    /// Ref updates committed together.
    pub updates: Vec<PublishRefUpdate>,
    /// Already-uploaded and verified immutable segment.
    pub segment: PublishSegment,
}

/// One atomic ref-only publication over objects already durable in the repository.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublishRefOnlyBatch {
    /// Repository receiving the publication.
    pub repository_id: Uuid,
    /// Active publication attempt for this ref update.
    pub attempt_id: Uuid,
    /// Authenticated Git actor receiving a durable receipt, when requested.
    pub receipt_actor_id: Option<Uuid>,
    /// Ref updates committed together.
    pub updates: Vec<PublishRefUpdate>,
}

/// Receipt for a committed publication generation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PublicationReceipt {
    generation: i64,
}

impl PublicationReceipt {
    pub(crate) const fn new(generation: i64) -> Self {
        Self { generation }
    }

    /// Returns the committed repository generation.
    #[must_use]
    pub const fn generation(self) -> i64 {
        self.generation
    }
}

/// Failure to atomically publish immutable metadata and a ref.
#[derive(Debug)]
pub enum PublicationError {
    /// `PostgreSQL` rejected a statement in the publication transaction.
    Database(Error),
    /// The ref no longer matched the caller's expected object ID.
    RefConflict,
    /// A direct publication targeted a protected ref.
    ProtectedRef,
    /// The atomic ref-update list was empty or exceeded its bound.
    RefUpdateCount {
        /// Supplied update count.
        actual: usize,
        /// Largest accepted update count.
        maximum: usize,
    },
    /// One ref was named more than once in an atomic update.
    DuplicateRef,
    /// A ref update specified neither an expected object nor a new object.
    InvalidRefTransition,
    /// The repository does not exist.
    RepositoryNotFound,
    /// The publication attempt is missing, completed, or belongs elsewhere.
    AttemptNotActive,
    /// One metadata value exceeds its fixed publication limit.
    MetadataLimitExceeded {
        /// Name of the rejected field.
        field: &'static str,
        /// Supplied value or byte length.
        actual: u64,
        /// Largest accepted value or byte length.
        maximum: u64,
    },
    /// One object range overflows or extends beyond its segment.
    InvalidObjectRange {
        /// Absolute object offset.
        offset: u64,
        /// Raw object body length.
        length: u64,
        /// Complete encoded segment length.
        segment_length: u64,
    },
    /// The segment uses an encoding this Forge build cannot read.
    UnsupportedSegmentFormat {
        /// Supplied segment format version.
        actual: u16,
        /// Segment format version supported by this build.
        supported: u16,
    },
    /// The segment key is not beneath the locked attempt's upload prefix.
    ObjectKeyOutsideAttempt,
    /// The segment key was not registered under the active attempt before upload.
    ObjectKeyNotProtected,
}

impl fmt::Display for PublicationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(error) => error.fmt(formatter),
            Self::RefConflict => formatter.write_str("ref changed before publication"),
            Self::ProtectedRef => {
                formatter.write_str("protected ref can be updated only by landing a change")
            }
            Self::RefUpdateCount { actual, maximum } => write!(
                formatter,
                "publication ref update count {actual} is outside 1..={maximum}"
            ),
            Self::DuplicateRef => formatter.write_str("publication updates one ref more than once"),
            Self::InvalidRefTransition => {
                formatter.write_str("publication ref update has no expected or new object")
            }
            Self::RepositoryNotFound => formatter.write_str("repository does not exist"),
            Self::AttemptNotActive => formatter.write_str("publication attempt is not active"),
            Self::MetadataLimitExceeded {
                field,
                actual,
                maximum,
            } => write!(
                formatter,
                "publication {field} {actual} exceeds maximum {maximum}"
            ),
            Self::InvalidObjectRange {
                offset,
                length,
                segment_length,
            } => write!(
                formatter,
                "object range {offset}+{length} exceeds segment length {segment_length}"
            ),
            Self::UnsupportedSegmentFormat { actual, supported } => write!(
                formatter,
                "segment format version {actual} is unsupported; expected {supported}"
            ),
            Self::ObjectKeyOutsideAttempt => {
                formatter.write_str("segment object key is outside the publication attempt")
            }
            Self::ObjectKeyNotProtected => {
                formatter.write_str("segment object key is not protected by the active attempt")
            }
        }
    }
}

impl StdError for PublicationError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            Self::RefConflict
            | Self::ProtectedRef
            | Self::RefUpdateCount { .. }
            | Self::DuplicateRef
            | Self::InvalidRefTransition
            | Self::RepositoryNotFound
            | Self::AttemptNotActive
            | Self::MetadataLimitExceeded { .. }
            | Self::InvalidObjectRange { .. }
            | Self::UnsupportedSegmentFormat { .. }
            | Self::ObjectKeyOutsideAttempt
            | Self::ObjectKeyNotProtected => None,
        }
    }
}

impl From<Error> for PublicationError {
    fn from(error: Error) -> Self {
        Self::Database(error)
    }
}

/// Publishes one segment catalog and an atomic ref-update batch in one transaction.
///
/// # Errors
///
/// Returns an error when the repository or active attempt does not exist, the
/// any ref compare-and-swap loses, metadata is invalid, or `PostgreSQL` rejects any
/// part of the transaction.
pub async fn publish_batch(
    client: &mut Client,
    publication: &PublishBatch,
) -> Result<PublicationReceipt, PublicationError> {
    let result = match validate_updates(&publication.updates)
        .and_then(|()| ValidatedMetadata::new(&publication.segment))
    {
        Ok(metadata) => {
            publish_updates(
                client,
                publication.repository_id,
                publication.attempt_id,
                publication.receipt_actor_id,
                &publication.updates,
                Some((&publication.segment, &metadata)),
            )
            .await
        }
        Err(error) => Err(error),
    };
    let rejection_reason = result
        .as_ref()
        .err()
        .and_then(publication_audit::rejection_reason);
    publication_audit::record_rejected(
        client,
        publication.repository_id,
        publication.attempt_id,
        publication.receipt_actor_id,
        &publication.updates,
        rejection_reason,
    )
    .await?;
    result
}

/// Publishes atomic ref updates that target only objects already durable in the repository.
///
/// # Errors
///
/// Returns an error when the repository or active attempt does not exist, any
/// ref compare-and-swap loses, or `PostgreSQL` rejects the transaction.
pub async fn publish_ref_only_batch(
    client: &mut Client,
    publication: &PublishRefOnlyBatch,
) -> Result<PublicationReceipt, PublicationError> {
    let result = match validate_updates(&publication.updates) {
        Ok(()) => {
            publish_updates(
                client,
                publication.repository_id,
                publication.attempt_id,
                publication.receipt_actor_id,
                &publication.updates,
                None,
            )
            .await
        }
        Err(error) => Err(error),
    };
    let rejection_reason = result
        .as_ref()
        .err()
        .and_then(publication_audit::rejection_reason);
    publication_audit::record_rejected(
        client,
        publication.repository_id,
        publication.attempt_id,
        publication.receipt_actor_id,
        &publication.updates,
        rejection_reason,
    )
    .await?;
    result
}

async fn publish_updates(
    client: &mut Client,
    repository_id: Uuid,
    attempt_id: Uuid,
    receipt_actor_id: Option<Uuid>,
    updates: &[PublishRefUpdate],
    segment: Option<(&PublishSegment, &ValidatedMetadata<'_>)>,
) -> Result<PublicationReceipt, PublicationError> {
    let transaction = client.transaction().await?;
    match lock_repository_and_attempt(
        &transaction,
        repository_id,
        attempt_id,
        segment.map(|(segment, _)| segment.object_key.as_str()),
    )
    .await?
    {
        PublicationRows::MissingRepository => {
            transaction.rollback().await?;
            return Err(PublicationError::RepositoryNotFound);
        }
        PublicationRows::AttemptNotActive => {
            transaction.rollback().await?;
            return Err(PublicationError::AttemptNotActive);
        }
        PublicationRows::Ready {
            upload_key_prefix,
            upload_protected,
        } => {
            if let Some((segment, _)) = segment {
                if !object_key_belongs_to_attempt(&upload_key_prefix, &segment.object_key) {
                    transaction.rollback().await?;
                    return Err(PublicationError::ObjectKeyOutsideAttempt);
                }
                if !upload_protected {
                    transaction.rollback().await?;
                    return Err(PublicationError::ObjectKeyNotProtected);
                }
            }
        }
    }
    if updates_include_protected_ref(&transaction, repository_id, updates).await? {
        transaction.rollback().await?;
        return Err(PublicationError::ProtectedRef);
    }
    if !refs_match_expected(&transaction, repository_id, updates).await? {
        transaction.rollback().await?;
        return Err(PublicationError::RefConflict);
    }
    let generation = next_generation(&transaction, repository_id).await?;
    catalog_publication(&transaction, repository_id, attempt_id, segment, generation).await?;
    write_refs(&transaction, repository_id, updates, generation).await?;
    append_change_revisions(&transaction, repository_id, updates, None).await?;
    if let Some(actor_id) = receipt_actor_id {
        record_publication_receipt(
            &transaction,
            repository_id,
            attempt_id,
            generation,
            actor_id,
            updates,
        )
        .await?;
        for update in updates {
            record_accepted_audit_event(
                &transaction,
                &AcceptedRepositoryAudit {
                    repository_id,
                    actor_id,
                    operation: forge_core::RepositoryAuditOperation::PublishRefs,
                    target: update.ref_name.as_str(),
                    idempotency_key: Some(attempt_id),
                },
            )
            .await?;
        }
    }
    transaction.commit().await?;
    Ok(PublicationReceipt::new(generation))
}

async fn updates_include_protected_ref(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    updates: &[PublishRefUpdate],
) -> Result<bool, PublicationError> {
    let ref_names = updates
        .iter()
        .map(|update| update.ref_name.as_str())
        .collect::<Vec<_>>();
    Ok(transaction
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM protected_refs \
             WHERE repository_id = $1 AND ref_name = ANY($2))",
            &[&repository_id, &&ref_names[..]],
        )
        .await?
        .try_get(0)?)
}

enum PublicationRows {
    Ready {
        upload_key_prefix: String,
        upload_protected: bool,
    },
    MissingRepository,
    AttemptNotActive,
}

struct ValidatedObject<'a> {
    object: &'a ObjectPublication,
    offset: i64,
    length: i64,
}

struct ValidatedMetadata<'a> {
    format_version: i32,
    segment_length: i64,
    locations: Vec<ValidatedObject<'a>>,
}

impl<'a> ValidatedMetadata<'a> {
    fn new(segment: &'a PublishSegment) -> Result<Self, PublicationError> {
        if segment.format_version != SEGMENT_FORMAT_VERSION {
            return Err(PublicationError::UnsupportedSegmentFormat {
                actual: segment.format_version,
                supported: SEGMENT_FORMAT_VERSION,
            });
        }
        validate_limit(
            "segment byte length",
            segment.byte_length,
            MAX_SEGMENT_BYTES,
        )?;
        validate_limit(
            "object count",
            u64::try_from(segment.objects.len()).unwrap_or(u64::MAX),
            u64::try_from(MAX_SEGMENT_OBJECTS).unwrap_or(u64::MAX),
        )?;
        validate_limit(
            "object key byte length",
            u64::try_from(segment.object_key.len()).unwrap_or(u64::MAX),
            MAX_OBJECT_KEY_BYTES,
        )?;
        let segment_length = database_integer(segment.byte_length)?;
        let locations = segment
            .objects
            .iter()
            .map(|object| {
                validate_limit(
                    "object byte length",
                    object.byte_length,
                    MAX_GIT_OBJECT_BYTES,
                )?;
                object
                    .byte_offset
                    .checked_add(object.byte_length)
                    .filter(|end| *end <= segment.byte_length)
                    .ok_or(PublicationError::InvalidObjectRange {
                        offset: object.byte_offset,
                        length: object.byte_length,
                        segment_length: segment.byte_length,
                    })?;
                let offset = database_integer(object.byte_offset)?;
                let length = database_integer(object.byte_length)?;
                Ok(ValidatedObject {
                    object,
                    offset,
                    length,
                })
            })
            .collect::<Result<Vec<_>, PublicationError>>()?;
        Ok(Self {
            format_version: i32::from(segment.format_version),
            segment_length,
            locations,
        })
    }
}

fn validate_updates(updates: &[PublishRefUpdate]) -> Result<(), PublicationError> {
    if updates.is_empty() || updates.len() > MAX_ATOMIC_REF_UPDATES {
        return Err(PublicationError::RefUpdateCount {
            actual: updates.len(),
            maximum: MAX_ATOMIC_REF_UPDATES,
        });
    }
    if updates
        .iter()
        .any(|update| update.expected_object_id.is_none() && update.new_object_id.is_none())
    {
        return Err(PublicationError::InvalidRefTransition);
    }
    let mut names = std::collections::HashSet::with_capacity(updates.len());
    if updates
        .iter()
        .any(|update| !names.insert(update.ref_name.as_str()))
    {
        return Err(PublicationError::DuplicateRef);
    }
    Ok(())
}

async fn lock_repository_and_attempt(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    attempt_id: Uuid,
    object_key: Option<&str>,
) -> Result<PublicationRows, PublicationError> {
    let repository = transaction
        .query_opt(
            "SELECT object_format FROM repositories WHERE id = $1 FOR UPDATE",
            &[&repository_id],
        )
        .await?;
    if repository.is_none() {
        return Ok(PublicationRows::MissingRepository);
    }
    let active_attempt = transaction
        .query_opt(
            "SELECT attempt.upload_key_prefix, EXISTS ( \
                 SELECT 1 FROM publication_uploads AS upload \
                 WHERE upload.repository_id = attempt.repository_id \
                   AND upload.publication_attempt_id = attempt.id \
                   AND upload.object_key = $3 \
             ) \
             FROM publication_attempts AS attempt \
             WHERE attempt.repository_id = $1 AND attempt.id = $2 \
               AND attempt.attempt_kind = 'push' AND attempt.state = 'active' \
               AND attempt.lease_expires_at > CURRENT_TIMESTAMP FOR UPDATE",
            &[&repository_id, &attempt_id, &object_key],
        )
        .await?;
    let Some(active_attempt) = active_attempt else {
        return Ok(PublicationRows::AttemptNotActive);
    };
    Ok(PublicationRows::Ready {
        upload_key_prefix: active_attempt.try_get(0)?,
        upload_protected: active_attempt.try_get(1)?,
    })
}

async fn next_generation(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
) -> Result<i64, PublicationError> {
    transaction
        .query_one(
            "SELECT COALESCE(MAX(generation), 0) + 1 \
             FROM publication_generations WHERE repository_id = $1",
            &[&repository_id],
        )
        .await?
        .try_get(0)
        .map_err(Into::into)
}

async fn refs_match_expected(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    updates: &[PublishRefUpdate],
) -> Result<bool, PublicationError> {
    let names = updates
        .iter()
        .map(|update| update.ref_name.as_str())
        .collect::<Vec<_>>();
    let current = transaction
        .query(
            "SELECT name, object_id FROM repository_refs \
             WHERE repository_id = $1 AND name = ANY($2)",
            &[&repository_id, &names],
        )
        .await?
        .into_iter()
        .map(|row| Ok((row.try_get::<_, String>(0)?, row.try_get::<_, Vec<u8>>(1)?)))
        .collect::<Result<HashMap<_, _>, tokio_postgres::Error>>()?;
    Ok(updates.iter().all(|update| {
        match (
            current.get(update.ref_name.as_str()),
            update.expected_object_id,
        ) {
            (None, None) => true,
            (Some(actual), Some(expected)) => actual.as_slice() == expected.as_bytes(),
            (None | Some(_), None | Some(_)) => false,
        }
    }))
}

async fn catalog_publication(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    attempt_id: Uuid,
    segment: Option<(&PublishSegment, &ValidatedMetadata<'_>)>,
    generation: i64,
) -> Result<(), PublicationError> {
    complete_push_attempt(transaction, repository_id, attempt_id).await?;
    transaction
        .execute(
            "INSERT INTO publication_generations \
             (repository_id, generation, publication_attempt_id) VALUES ($1, $2, $3)",
            &[&repository_id, &generation, &attempt_id],
        )
        .await?;
    let Some((segment, metadata)) = segment else {
        return Ok(());
    };
    transaction
        .execute(
            "INSERT INTO segments \
             (repository_id, id, generation, publication_attempt_id, object_key, \
              format_version, byte_length, checksum) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
            &[
                &repository_id,
                &segment.id,
                &generation,
                &attempt_id,
                &segment.object_key,
                &metadata.format_version,
                &metadata.segment_length,
                &segment.checksum.as_slice(),
            ],
        )
        .await?;
    let object_ids = metadata
        .locations
        .iter()
        .map(|location| location.object.id.as_bytes().as_slice())
        .collect::<Vec<_>>();
    let offsets = metadata
        .locations
        .iter()
        .map(|location| location.offset)
        .collect::<Vec<_>>();
    let lengths = metadata
        .locations
        .iter()
        .map(|location| location.length)
        .collect::<Vec<_>>();
    let kinds = metadata
        .locations
        .iter()
        .map(ValidatedObject::database_kind)
        .collect::<Vec<_>>();
    transaction
        .execute(
            "INSERT INTO object_locations \
             (repository_id, object_format, object_id, segment_id, byte_offset, \
              byte_length, object_kind) \
             SELECT $1, 'sha1', object_id, $2, byte_offset, byte_length, object_kind \
             FROM UNNEST($3::bytea[], $4::bigint[], $5::bigint[], $6::text[]) \
             AS locations(object_id, byte_offset, byte_length, object_kind) \
             ON CONFLICT (repository_id, object_format, object_id) DO NOTHING",
            &[
                &repository_id,
                &segment.id,
                &object_ids,
                &offsets,
                &lengths,
                &kinds,
            ],
        )
        .await?;
    Ok(())
}

async fn complete_push_attempt(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    attempt_id: Uuid,
) -> Result<(), PublicationError> {
    let updated = transaction
        .execute(
            "UPDATE publication_attempts \
             SET state = 'published', completed_at = CURRENT_TIMESTAMP, lease_expires_at = NULL \
             WHERE repository_id = $1 AND id = $2 AND attempt_kind = 'push' \
               AND state = 'active'",
            &[&repository_id, &attempt_id],
        )
        .await?;
    if updated != 1 {
        return Err(PublicationError::AttemptNotActive);
    }
    Ok(())
}

async fn write_refs(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    updates: &[PublishRefUpdate],
    generation: i64,
) -> Result<(), PublicationError> {
    let deleted_names = updates
        .iter()
        .filter(|update| update.new_object_id.is_none())
        .map(|update| update.ref_name.as_str())
        .collect::<Vec<_>>();
    if !deleted_names.is_empty() {
        transaction
            .execute(
                "DELETE FROM repository_refs \
                 WHERE repository_id = $1 AND name = ANY($2)",
                &[&repository_id, &&deleted_names[..]],
            )
            .await?;
    }
    let published = updates
        .iter()
        .filter_map(|update| {
            update
                .new_object_id
                .as_ref()
                .map(|object_id| (update.ref_name.as_str(), object_id.as_bytes().as_slice()))
        })
        .collect::<Vec<_>>();
    if published.is_empty() {
        return Ok(());
    }
    let names = published.iter().map(|(name, _)| *name).collect::<Vec<_>>();
    let object_ids = published
        .iter()
        .map(|(_, object_id)| *object_id)
        .collect::<Vec<_>>();
    transaction
        .execute(
            "INSERT INTO repository_refs \
             (repository_id, name, object_format, object_id, generation) \
             SELECT $1, updates.name, 'sha1', updates.object_id, $2 \
             FROM UNNEST($3::text[], $4::bytea[]) AS updates(name, object_id) \
             ON CONFLICT (repository_id, name) DO UPDATE \
             SET object_id = EXCLUDED.object_id, generation = EXCLUDED.generation, \
                 updated_at = CURRENT_TIMESTAMP",
            &[&repository_id, &generation, &names, &object_ids],
        )
        .await?;
    Ok(())
}

impl ValidatedObject<'_> {
    const fn database_kind(&self) -> &'static str {
        match self.object.kind {
            GitObjectKind::Blob => "blob",
            GitObjectKind::Tree => "tree",
            GitObjectKind::Commit => "commit",
            GitObjectKind::Tag => "tag",
        }
    }
}

fn database_integer(value: u64) -> Result<i64, PublicationError> {
    i64::try_from(value).map_err(|_| PublicationError::MetadataLimitExceeded {
        field: "database integer",
        actual: value,
        maximum: i64::MAX as u64,
    })
}

const fn validate_limit(
    field: &'static str,
    actual: u64,
    maximum: u64,
) -> Result<(), PublicationError> {
    if actual > maximum {
        return Err(PublicationError::MetadataLimitExceeded {
            field,
            actual,
            maximum,
        });
    }
    Ok(())
}
