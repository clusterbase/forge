use tokio_postgres::{Client, Error, Transaction};
use uuid::Uuid;

mod types;

pub use types::{
    IMPORT_ATTEMPT_SECONDS, ImportAttemptState, ImportAttemptStatus, ImportRef,
    ImportRefPageReceipt, ImportSegment, ImportSegmentReceipt, RepositoryImportError,
    SealedImportObject, SealedImportSegment, SealedRepositoryImport, StageImportRefPage,
    StageImportSegment, import_ref_page_checksum, import_segment_object_key,
};

mod finalization;
pub use finalization::{
    fail_sealed_repository_import, publish_repository_import, seal_repository_import,
};

mod ref_staging;
pub use ref_staging::stage_import_ref_page;

mod segment_staging;
pub use segment_staging::stage_import_segment;

async fn load_ref_page_receipt(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    attempt_id: Uuid,
    position: u16,
) -> Result<Option<ImportRefPageReceipt>, RepositoryImportError> {
    let database_position =
        i16::try_from(position).map_err(|_| RepositoryImportError::InvalidStoredMetadata)?;
    transaction
        .query_opt(
            "SELECT checksum, ref_count FROM import_ref_pages \
             WHERE repository_id = $1 AND import_attempt_id = $2 AND position = $3",
            &[&repository_id, &attempt_id, &database_position],
        )
        .await?
        .map(|row| ref_page_receipt_from_row(position, &row, 0))
        .transpose()
}

fn ref_page_receipt_from_row(
    position: u16,
    row: &tokio_postgres::Row,
    offset: usize,
) -> Result<ImportRefPageReceipt, RepositoryImportError> {
    Ok(ImportRefPageReceipt {
        position,
        checksum: row
            .try_get::<_, &[u8]>(offset)?
            .try_into()
            .map_err(|_| RepositoryImportError::InvalidStoredMetadata)?,
        ref_count: usize::try_from(row.try_get::<_, i16>(offset + 1)?)
            .map_err(|_| RepositoryImportError::InvalidStoredMetadata)?,
    })
}

const fn validate_maximum(
    field: &'static str,
    actual: u64,
    maximum: u64,
) -> Result<(), RepositoryImportError> {
    if actual > maximum {
        Err(RepositoryImportError::LimitExceeded {
            field,
            actual,
            maximum,
        })
    } else {
        Ok(())
    }
}

async fn lock_active_import(
    transaction: &Transaction<'_>,
    actor_id: Uuid,
    repository_id: Uuid,
    attempt_id: Uuid,
) -> Result<(), RepositoryImportError> {
    lock_writable_repository(transaction, actor_id, repository_id).await?;
    expire_import(transaction, repository_id, attempt_id).await?;
    let row = transaction
        .query_opt(
            "SELECT actor_id FROM publication_attempts \
             WHERE repository_id = $1 AND id = $2 AND attempt_kind = 'import' \
               AND state = 'active' AND lease_expires_at > CURRENT_TIMESTAMP \
             FOR UPDATE",
            &[&repository_id, &attempt_id],
        )
        .await?;
    let Some(row) = row else {
        return Err(RepositoryImportError::AttemptNotActive);
    };
    if row.try_get::<_, Uuid>(0)? != actor_id {
        return Err(RepositoryImportError::PermissionDenied);
    }
    Ok(())
}

async fn load_segment_receipt(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    attempt_id: Uuid,
    position: u16,
) -> Result<Option<ImportSegmentReceipt>, RepositoryImportError> {
    let database_position =
        i16::try_from(position).map_err(|_| RepositoryImportError::InvalidStoredMetadata)?;
    transaction
        .query_opt(
            "SELECT checksum, byte_length, object_count FROM import_segments \
             WHERE repository_id = $1 AND import_attempt_id = $2 AND position = $3",
            &[&repository_id, &attempt_id, &database_position],
        )
        .await?
        .map(|row| segment_receipt_from_row(position, &row, 0))
        .transpose()
}

fn segment_receipt_from_row(
    position: u16,
    row: &tokio_postgres::Row,
    offset: usize,
) -> Result<ImportSegmentReceipt, RepositoryImportError> {
    let checksum = row.try_get::<_, &[u8]>(offset)?;
    Ok(ImportSegmentReceipt {
        position,
        checksum: checksum
            .try_into()
            .map_err(|_| RepositoryImportError::InvalidStoredMetadata)?,
        byte_length: u64::try_from(row.try_get::<_, i64>(offset + 1)?)
            .map_err(|_| RepositoryImportError::InvalidStoredMetadata)?,
        object_count: usize::try_from(row.try_get::<_, i32>(offset + 2)?)
            .map_err(|_| RepositoryImportError::InvalidStoredMetadata)?,
    })
}

/// Starts or idempotently resumes one empty-repository import.
///
/// # Errors
///
/// Returns a typed rejection when the repository is missing, non-empty,
/// unauthorized, or already bound to another import, or when persistence fails.
pub async fn start_repository_import(
    client: &mut Client,
    actor_id: Uuid,
    repository_id: Uuid,
    attempt_id: Uuid,
    snapshot_checksum: [u8; 32],
) -> Result<ImportAttemptStatus, RepositoryImportError> {
    let transaction = client.transaction().await?;
    lock_writable_repository(&transaction, actor_id, repository_id).await?;
    if attempt_identity_conflicts(&transaction, repository_id, attempt_id).await? {
        transaction.rollback().await?;
        return Err(RepositoryImportError::AttemptConflict);
    }
    expire_repository_imports(&transaction, repository_id).await?;
    if let Some(status) = load_import(&transaction, repository_id, attempt_id).await? {
        if status.snapshot_checksum != snapshot_checksum
            || import_actor(&transaction, repository_id, attempt_id).await? != Some(actor_id)
        {
            transaction.rollback().await?;
            return Err(RepositoryImportError::AttemptConflict);
        }
        transaction.commit().await?;
        return Ok(status);
    }
    if repository_has_published_state(&transaction, repository_id).await? {
        transaction.rollback().await?;
        return Err(RepositoryImportError::RepositoryNotEmpty);
    }
    if repository_has_open_import(&transaction, repository_id).await? {
        transaction.rollback().await?;
        return Err(RepositoryImportError::AttemptInProgress);
    }
    let upload_key_prefix = format!("repositories/{repository_id}/imports/{attempt_id}/");
    let inserted = transaction
        .query_opt(
            "INSERT INTO publication_attempts \
             (id, repository_id, state, upload_key_prefix, command_checksum, \
              lease_expires_at, attempt_kind, actor_id) \
             VALUES ($1, $2, 'active', $3, $4, \
                     CURRENT_TIMESTAMP + ($5::BIGINT * INTERVAL '1 second'), \
                     'import', $6) \
             ON CONFLICT DO NOTHING RETURNING id",
            &[
                &attempt_id,
                &repository_id,
                &upload_key_prefix,
                &snapshot_checksum.as_slice(),
                &IMPORT_ATTEMPT_SECONDS,
                &actor_id,
            ],
        )
        .await?;
    if inserted.is_none() {
        transaction.rollback().await?;
        return Err(RepositoryImportError::AttemptConflict);
    }
    let status = load_import(&transaction, repository_id, attempt_id)
        .await?
        .ok_or(RepositoryImportError::InvalidStoredMetadata)?;
    transaction.commit().await?;
    Ok(status)
}

async fn attempt_identity_conflicts(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    attempt_id: Uuid,
) -> Result<bool, Error> {
    let identity = transaction
        .query_opt(
            "SELECT repository_id, attempt_kind FROM publication_attempts WHERE id = $1",
            &[&attempt_id],
        )
        .await?;
    let Some(row) = identity else {
        return Ok(false);
    };
    Ok(row.try_get::<_, Uuid>(0)? != repository_id || row.try_get::<_, &str>(1)? != "import")
}

/// Returns one actor-bound import's durable resumable status.
///
/// # Errors
///
/// Returns a typed rejection when the repository or attempt is unavailable to
/// the actor, stored metadata is invalid, or persistence fails.
pub async fn find_repository_import(
    client: &mut Client,
    actor_id: Uuid,
    repository_id: Uuid,
    attempt_id: Uuid,
) -> Result<ImportAttemptStatus, RepositoryImportError> {
    let transaction = client.transaction().await?;
    lock_writable_repository(&transaction, actor_id, repository_id).await?;
    expire_import(&transaction, repository_id, attempt_id).await?;
    let status = load_import(&transaction, repository_id, attempt_id)
        .await?
        .ok_or(RepositoryImportError::AttemptNotFound)?;
    if import_actor(&transaction, repository_id, attempt_id).await? != Some(actor_id) {
        transaction.rollback().await?;
        return Err(RepositoryImportError::PermissionDenied);
    }
    transaction.commit().await?;
    Ok(status)
}

async fn lock_writable_repository(
    transaction: &Transaction<'_>,
    actor_id: Uuid,
    repository_id: Uuid,
) -> Result<(), RepositoryImportError> {
    if transaction
        .query_opt(
            "SELECT id FROM repositories WHERE id = $1 FOR UPDATE",
            &[&repository_id],
        )
        .await?
        .is_none()
    {
        return Err(RepositoryImportError::RepositoryNotFound);
    }
    let writable: bool = transaction
        .query_one(
            "SELECT EXISTS ( \
                 SELECT 1 FROM repository_permissions \
                 WHERE repository_id = $1 AND actor_id = $2 AND permission = 'write' \
             )",
            &[&repository_id, &actor_id],
        )
        .await?
        .try_get(0)?;
    if writable {
        Ok(())
    } else {
        Err(RepositoryImportError::PermissionDenied)
    }
}

async fn repository_has_published_state(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
) -> Result<bool, Error> {
    transaction
        .query_one(
            "SELECT EXISTS ( \
                 SELECT 1 FROM repository_refs WHERE repository_id = $1 \
                 UNION ALL \
                 SELECT 1 FROM publication_generations WHERE repository_id = $1 \
             )",
            &[&repository_id],
        )
        .await?
        .try_get(0)
}

async fn repository_has_open_import(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
) -> Result<bool, Error> {
    transaction
        .query_one(
            "SELECT EXISTS ( \
                 SELECT 1 FROM publication_attempts \
                 WHERE repository_id = $1 AND attempt_kind = 'import' \
                   AND state IN ('active', 'sealed') \
             )",
            &[&repository_id],
        )
        .await?
        .try_get(0)
}

async fn expire_import(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    attempt_id: Uuid,
) -> Result<(), Error> {
    transaction
        .execute(
            "UPDATE publication_attempts \
             SET state = 'failed', completed_at = CURRENT_TIMESTAMP, lease_expires_at = NULL \
             WHERE repository_id = $1 AND id = $2 AND attempt_kind = 'import' \
               AND state IN ('active', 'sealed') \
               AND lease_expires_at <= CURRENT_TIMESTAMP",
            &[&repository_id, &attempt_id],
        )
        .await?;
    Ok(())
}

async fn expire_repository_imports(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
) -> Result<(), Error> {
    transaction
        .execute(
            "UPDATE publication_attempts \
             SET state = 'failed', completed_at = CURRENT_TIMESTAMP, lease_expires_at = NULL \
             WHERE repository_id = $1 AND attempt_kind = 'import' \
               AND state IN ('active', 'sealed') \
               AND lease_expires_at <= CURRENT_TIMESTAMP",
            &[&repository_id],
        )
        .await?;
    Ok(())
}

async fn import_actor(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    attempt_id: Uuid,
) -> Result<Option<Uuid>, Error> {
    transaction
        .query_opt(
            "SELECT actor_id FROM publication_attempts \
             WHERE repository_id = $1 AND id = $2 AND attempt_kind = 'import'",
            &[&repository_id, &attempt_id],
        )
        .await?
        .map(|row| row.try_get(0))
        .transpose()
}

async fn load_import(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    attempt_id: Uuid,
) -> Result<Option<ImportAttemptStatus>, RepositoryImportError> {
    let row = transaction
        .query_opt(
            "SELECT state, command_checksum, \
                    FLOOR(EXTRACT(EPOCH FROM lease_expires_at))::BIGINT \
             FROM publication_attempts \
             WHERE repository_id = $1 AND id = $2 AND attempt_kind = 'import'",
            &[&repository_id, &attempt_id],
        )
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let checksum = row.try_get::<_, &[u8]>(1)?;
    let snapshot_checksum = checksum
        .try_into()
        .map_err(|_| RepositoryImportError::InvalidStoredMetadata)?;
    let state = match row.try_get::<_, &str>(0)? {
        "active" => ImportAttemptState::Active,
        "sealed" => ImportAttemptState::Sealed,
        "published" => ImportAttemptState::Published,
        "failed" => ImportAttemptState::Failed,
        _ => return Err(RepositoryImportError::InvalidStoredMetadata),
    };
    let segments = transaction
        .query(
            "SELECT position, checksum, byte_length, object_count FROM import_segments \
             WHERE repository_id = $1 AND import_attempt_id = $2 ORDER BY position",
            &[&repository_id, &attempt_id],
        )
        .await?
        .into_iter()
        .map(|row| {
            let position = u16::try_from(row.try_get::<_, i16>(0)?)
                .map_err(|_| RepositoryImportError::InvalidStoredMetadata)?;
            segment_receipt_from_row(position, &row, 1)
        })
        .collect::<Result<Vec<_>, RepositoryImportError>>()?;
    let ref_pages = transaction
        .query(
            "SELECT position, checksum, ref_count FROM import_ref_pages \
             WHERE repository_id = $1 AND import_attempt_id = $2 ORDER BY position",
            &[&repository_id, &attempt_id],
        )
        .await?
        .into_iter()
        .map(|row| {
            let position = u16::try_from(row.try_get::<_, i16>(0)?)
                .map_err(|_| RepositoryImportError::InvalidStoredMetadata)?;
            ref_page_receipt_from_row(position, &row, 1)
        })
        .collect::<Result<Vec<_>, RepositoryImportError>>()?;
    Ok(Some(ImportAttemptStatus {
        repository_id,
        attempt_id,
        state,
        snapshot_checksum,
        expires_at_unix_seconds: row.try_get(2)?,
        segments,
        ref_pages,
    }))
}
