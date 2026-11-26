use std::{error::Error as StdError, fmt};

use tokio_postgres::{Client, Error};
use uuid::Uuid;

use crate::{MAX_OBJECT_KEY_BYTES, PublicationReceipt};

/// Fixed lifetime of one active publication lease.
pub const PUBLICATION_LEASE_SECONDS: i64 = 300;
/// Maximum attempts or uploads changed by one maintenance statement.
pub const MAX_PUBLICATION_MAINTENANCE_BATCH: usize = 1_024;

/// One failed unpublished upload newly placed in garbage-collection quarantine.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QuarantinedPublicationUpload {
    object_key: String,
}

impl QuarantinedPublicationUpload {
    /// Returns the repository-scoped immutable key awaiting a later GC pass.
    #[must_use]
    pub fn object_key(&self) -> &str {
        &self.object_key
    }
}

/// Result of claiming a command-bound publication attempt.
#[derive(Debug)]
pub enum PublicationAttemptStart {
    /// This caller created the attempt and owns its workflow.
    Started(PublicationAttempt),
    /// The identical command was already published.
    Published(PublicationReceipt),
}

/// One active publication attempt and its repository-scoped upload prefix.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublicationAttempt {
    repository_id: Uuid,
    id: Uuid,
    upload_key_prefix: String,
}

impl PublicationAttempt {
    /// Returns the repository receiving the publication.
    #[must_use]
    pub const fn repository_id(&self) -> Uuid {
        self.repository_id
    }

    /// Returns the caller-supplied idempotency identity for this attempt.
    #[must_use]
    pub const fn id(&self) -> Uuid {
        self.id
    }

    /// Returns the only object-store key prefix valid for this attempt.
    #[must_use]
    pub fn upload_key_prefix(&self) -> &str {
        &self.upload_key_prefix
    }
}

/// Failure to start or terminally fail a publication attempt.
#[derive(Debug)]
pub enum PublicationAttemptError {
    /// `PostgreSQL` rejected the attempt transition.
    Database(Error),
    /// The target repository does not exist.
    RepositoryNotFound,
    /// The attempt does not exist or has already failed.
    AttemptNotActive,
    /// Another caller is already executing the identical attempt.
    AttemptInProgress,
    /// The attempt identity is already bound to a different command.
    AttemptConflict,
    /// An upload key was not bounded beneath its attempt-owned prefix.
    InvalidUploadKey,
    /// One maintenance statement exceeded its fixed row budget.
    MaintenanceLimitExceeded {
        /// Requested row limit.
        actual: usize,
        /// Largest accepted row limit.
        maximum: usize,
    },
}

impl fmt::Display for PublicationAttemptError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(error) => error.fmt(formatter),
            Self::RepositoryNotFound => formatter.write_str("repository does not exist"),
            Self::AttemptNotActive => formatter.write_str("publication attempt is not active"),
            Self::AttemptInProgress => formatter.write_str("publication attempt is in progress"),
            Self::AttemptConflict => {
                formatter.write_str("publication attempt belongs to a different command")
            }
            Self::InvalidUploadKey => formatter.write_str("invalid publication upload key"),
            Self::MaintenanceLimitExceeded { actual, maximum } => write!(
                formatter,
                "publication maintenance limit {actual} exceeds maximum {maximum}"
            ),
        }
    }
}

impl StdError for PublicationAttemptError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            Self::RepositoryNotFound
            | Self::AttemptNotActive
            | Self::AttemptInProgress
            | Self::AttemptConflict
            | Self::InvalidUploadKey
            | Self::MaintenanceLimitExceeded { .. } => None,
        }
    }
}

impl From<Error> for PublicationAttemptError {
    fn from(error: Error) -> Self {
        Self::Database(error)
    }
}

/// Starts one bounded publication attempt.
///
/// # Errors
///
/// Returns an error when the repository is missing, the attempt is active or
/// failed, its identity belongs to another command, or `PostgreSQL` rejects
/// the transition.
pub async fn start_publication_attempt(
    client: &Client,
    repository_id: Uuid,
    attempt_id: Uuid,
    command_checksum: [u8; 32],
) -> Result<PublicationAttemptStart, PublicationAttemptError> {
    let upload_key_prefix = format!("repositories/{repository_id}/attempts/{attempt_id}/");
    let row = client
        .query_opt(
            "INSERT INTO publication_attempts \
             (id, repository_id, state, upload_key_prefix, command_checksum, lease_expires_at) \
             SELECT $1, $2, 'active', $3, $4, \
                    CURRENT_TIMESTAMP + ($5::bigint * INTERVAL '1 second') \
             FROM repositories WHERE id = $2 \
             ON CONFLICT (id) DO NOTHING \
             RETURNING repository_id, id, upload_key_prefix",
            &[
                &attempt_id,
                &repository_id,
                &upload_key_prefix,
                &command_checksum.as_slice(),
                &PUBLICATION_LEASE_SECONDS,
            ],
        )
        .await?;
    if let Some(row) = row {
        return Ok(PublicationAttemptStart::Started(PublicationAttempt {
            repository_id: row.try_get(0)?,
            id: row.try_get(1)?,
            upload_key_prefix: row.try_get(2)?,
        }));
    }
    let existing = client
        .query_opt(
            "SELECT repository_id, state, command_checksum, attempt_kind \
             FROM publication_attempts WHERE id = $1",
            &[&attempt_id],
        )
        .await?;
    let Some(existing) = existing else {
        return Err(PublicationAttemptError::RepositoryNotFound);
    };
    let existing_repository: Uuid = existing.try_get(0)?;
    let existing_checksum: &[u8] = existing.try_get(2)?;
    if existing_repository != repository_id
        || existing_checksum != command_checksum
        || existing.try_get::<_, &str>(3)? != "push"
    {
        return Err(PublicationAttemptError::AttemptConflict);
    }
    match existing.try_get::<_, &str>(1)? {
        "active" => Err(PublicationAttemptError::AttemptInProgress),
        "published" => {
            let row = client
                .query_one(
                    "SELECT generation FROM publication_generations \
                     WHERE repository_id = $1 AND publication_attempt_id = $2",
                    &[&repository_id, &attempt_id],
                )
                .await?;
            Ok(PublicationAttemptStart::Published(PublicationReceipt::new(
                row.try_get(0)?,
            )))
        }
        _ => Err(PublicationAttemptError::AttemptNotActive),
    }
}

/// Marks an active attempt failed, allowing its unreachable uploads to be collected.
///
/// Repeating the transition for an already-failed attempt succeeds.
///
/// # Errors
///
/// Returns an error when the attempt is missing, already published, or
/// `PostgreSQL` rejects the transition.
pub async fn fail_publication_attempt(
    client: &Client,
    repository_id: Uuid,
    attempt_id: Uuid,
) -> Result<(), PublicationAttemptError> {
    if client
        .query_opt(
            "UPDATE publication_attempts \
             SET state = 'failed', completed_at = CURRENT_TIMESTAMP, lease_expires_at = NULL \
             WHERE repository_id = $1 AND id = $2 AND attempt_kind = 'push' \
               AND state = 'active' \
             RETURNING id",
            &[&repository_id, &attempt_id],
        )
        .await?
        .is_some()
    {
        return Ok(());
    }
    let state = client
        .query_opt(
            "SELECT state FROM publication_attempts \
             WHERE repository_id = $1 AND id = $2 AND attempt_kind = 'push'",
            &[&repository_id, &attempt_id],
        )
        .await?
        .map(|row| row.try_get::<_, String>(0))
        .transpose()?;
    if state.as_deref() == Some("failed") {
        Ok(())
    } else {
        Err(PublicationAttemptError::AttemptNotActive)
    }
}

/// Registers one attempt-owned upload key and renews its unexpired lease.
///
/// # Errors
///
/// Returns an error when the key is invalid or the attempt is not active with
/// an unexpired lease.
pub async fn protect_publication_upload(
    client: &Client,
    repository_id: Uuid,
    attempt_id: Uuid,
    object_key: &str,
) -> Result<(), PublicationAttemptError> {
    let push_prefix = format!("repositories/{repository_id}/attempts/{attempt_id}/");
    let import_prefix = format!("repositories/{repository_id}/imports/{attempt_id}/");
    if object_key.is_empty()
        || object_key.len() > usize::try_from(MAX_OBJECT_KEY_BYTES).unwrap_or(usize::MAX)
        || object_key
            .strip_prefix(&push_prefix)
            .or_else(|| object_key.strip_prefix(&import_prefix))
            .is_none_or(|suffix| {
                suffix.is_empty()
                    || suffix.split('/').any(|component| {
                        component.is_empty() || component == "." || component == ".."
                    })
            })
    {
        return Err(PublicationAttemptError::InvalidUploadKey);
    }
    let renewed = client
        .query_one(
            "WITH renewed AS ( \
                 UPDATE publication_attempts \
                 SET lease_expires_at = CASE attempt_kind \
                     WHEN 'import' THEN lease_expires_at \
                     ELSE CURRENT_TIMESTAMP + ($4::bigint * INTERVAL '1 second') \
                 END \
                 WHERE repository_id = $1 AND id = $2 AND state = 'active' \
                   AND lease_expires_at > CURRENT_TIMESTAMP \
                   AND LEFT($3, OCTET_LENGTH(upload_key_prefix)) = upload_key_prefix \
                   AND OCTET_LENGTH($3) > OCTET_LENGTH(upload_key_prefix) \
                 RETURNING repository_id, id \
             ), registered AS ( \
                 INSERT INTO publication_uploads \
                     (repository_id, publication_attempt_id, object_key) \
                 SELECT repository_id, id, $3 FROM renewed \
                 ON CONFLICT (repository_id, publication_attempt_id, object_key) DO NOTHING \
             ) \
             SELECT EXISTS (SELECT 1 FROM renewed)",
            &[
                &repository_id,
                &attempt_id,
                &object_key,
                &PUBLICATION_LEASE_SECONDS,
            ],
        )
        .await?
        .try_get(0)?;
    if renewed {
        Ok(())
    } else {
        Err(PublicationAttemptError::AttemptNotActive)
    }
}

/// Renews one active, unexpired publication lease.
///
/// # Errors
///
/// Returns an error when the attempt is not active with an unexpired lease.
pub async fn renew_publication_attempt(
    client: &Client,
    repository_id: Uuid,
    attempt_id: Uuid,
) -> Result<(), PublicationAttemptError> {
    if client
        .query_opt(
            "UPDATE publication_attempts \
             SET lease_expires_at = CURRENT_TIMESTAMP \
                 + ($3::bigint * INTERVAL '1 second') \
             WHERE repository_id = $1 AND id = $2 AND attempt_kind = 'push' \
               AND state = 'active' \
               AND lease_expires_at > CURRENT_TIMESTAMP \
             RETURNING id",
            &[&repository_id, &attempt_id, &PUBLICATION_LEASE_SECONDS],
        )
        .await?
        .is_some()
    {
        Ok(())
    } else {
        Err(PublicationAttemptError::AttemptNotActive)
    }
}

/// Terminally fails a bounded batch of expired open attempts.
///
/// # Errors
///
/// Returns an error when the limit is invalid or `PostgreSQL` rejects the
/// transition.
pub async fn expire_stale_publication_attempts(
    client: &Client,
    limit: usize,
) -> Result<u64, PublicationAttemptError> {
    let limit = maintenance_limit(limit)?;
    let rows = client
        .query(
            "WITH stale AS ( \
                 SELECT repository_id, id FROM publication_attempts \
                 WHERE state IN ('active', 'sealed') \
                   AND lease_expires_at <= CURRENT_TIMESTAMP \
                 ORDER BY lease_expires_at, repository_id, id \
                 LIMIT $1 FOR UPDATE SKIP LOCKED \
             ) \
             UPDATE publication_attempts AS attempt \
             SET state = 'failed', completed_at = CURRENT_TIMESTAMP, lease_expires_at = NULL \
             FROM stale \
             WHERE attempt.repository_id = stale.repository_id AND attempt.id = stale.id \
             RETURNING attempt.id",
            &[&limit],
        )
        .await?;
    Ok(u64::try_from(rows.len()).unwrap_or(u64::MAX))
}

/// Quarantines a bounded batch of failed uploads absent from the published catalog.
///
/// Quarantine is non-destructive. A later garbage-collection phase must confirm
/// the key remains unreachable before deleting it.
///
/// # Errors
///
/// Returns an error when the limit is invalid or `PostgreSQL` rejects the
/// transition.
pub async fn quarantine_unpublished_uploads(
    client: &Client,
    limit: usize,
) -> Result<Vec<QuarantinedPublicationUpload>, PublicationAttemptError> {
    let limit = maintenance_limit(limit)?;
    client
        .query(
            "WITH candidates AS ( \
                 SELECT upload.repository_id, upload.publication_attempt_id, upload.object_key \
                 FROM publication_uploads AS upload \
                 JOIN publication_attempts AS attempt \
                   ON attempt.repository_id = upload.repository_id \
                  AND attempt.id = upload.publication_attempt_id \
                 LEFT JOIN segments AS segment \
                   ON segment.repository_id = upload.repository_id \
                  AND segment.object_key = upload.object_key \
                 WHERE attempt.state = 'failed' AND upload.quarantined_at IS NULL \
                   AND segment.id IS NULL \
                 ORDER BY upload.registered_at, upload.repository_id, \
                          upload.publication_attempt_id, upload.object_key \
                 LIMIT $1 FOR UPDATE OF upload SKIP LOCKED \
             ) \
             UPDATE publication_uploads AS upload \
             SET quarantined_at = CURRENT_TIMESTAMP \
             FROM candidates \
             WHERE upload.repository_id = candidates.repository_id \
               AND upload.publication_attempt_id = candidates.publication_attempt_id \
               AND upload.object_key = candidates.object_key \
             RETURNING upload.object_key",
            &[&limit],
        )
        .await?
        .into_iter()
        .map(|row| {
            Ok(QuarantinedPublicationUpload {
                object_key: row.try_get(0)?,
            })
        })
        .collect()
}

fn maintenance_limit(limit: usize) -> Result<i64, PublicationAttemptError> {
    if limit > MAX_PUBLICATION_MAINTENANCE_BATCH {
        return Err(PublicationAttemptError::MaintenanceLimitExceeded {
            actual: limit,
            maximum: MAX_PUBLICATION_MAINTENANCE_BATCH,
        });
    }
    i64::try_from(limit).map_err(|_| PublicationAttemptError::MaintenanceLimitExceeded {
        actual: limit,
        maximum: MAX_PUBLICATION_MAINTENANCE_BATCH,
    })
}
