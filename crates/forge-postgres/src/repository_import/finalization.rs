use forge_core::{GitObjectId, GitObjectKind, GitRefName};
use tokio_postgres::{Client, Transaction};
use uuid::Uuid;

use super::{
    ImportRef, RepositoryImportError, SealedImportObject, SealedImportSegment,
    SealedRepositoryImport, expire_import, lock_writable_repository,
    repository_has_published_state,
};
use crate::audit_history::{AcceptedRepositoryAudit, record_accepted_audit_event};

/// Closes an active import only when every expected position is durable.
///
/// # Errors
///
/// Returns a typed rejection when the actor, lifecycle, repository state, or
/// exact contiguous manifest does not permit sealing.
pub async fn seal_repository_import(
    client: &mut Client,
    actor_id: Uuid,
    repository_id: Uuid,
    attempt_id: Uuid,
    expected_segments: usize,
    expected_ref_pages: usize,
) -> Result<SealedRepositoryImport, RepositoryImportError> {
    let transaction = client.transaction().await?;
    lock_writable_repository(&transaction, actor_id, repository_id).await?;
    expire_import(&transaction, repository_id, attempt_id).await?;
    let row = transaction
        .query_opt(
            "SELECT actor_id, state FROM publication_attempts \
             WHERE repository_id = $1 AND id = $2 AND attempt_kind = 'import' FOR UPDATE",
            &[&repository_id, &attempt_id],
        )
        .await?
        .ok_or(RepositoryImportError::AttemptNotFound)?;
    if row.try_get::<_, Uuid>(0)? != actor_id {
        transaction.rollback().await?;
        return Err(RepositoryImportError::PermissionDenied);
    }
    match row.try_get::<_, &str>(1)? {
        "active" => {
            if repository_has_published_state(&transaction, repository_id).await?
                || !manifest_positions_match(
                    &transaction,
                    repository_id,
                    attempt_id,
                    expected_segments,
                    expected_ref_pages,
                )
                .await?
            {
                transaction.rollback().await?;
                return Err(RepositoryImportError::IncompleteManifest);
            }
            transaction
                .execute(
                    "UPDATE publication_attempts SET state = 'sealed' \
                     WHERE repository_id = $1 AND id = $2 AND state = 'active'",
                    &[&repository_id, &attempt_id],
                )
                .await?;
        }
        "sealed" | "published" => {
            if !manifest_positions_match(
                &transaction,
                repository_id,
                attempt_id,
                expected_segments,
                expected_ref_pages,
            )
            .await?
            {
                transaction.rollback().await?;
                return Err(RepositoryImportError::IncompleteManifest);
            }
        }
        _ => {
            transaction.rollback().await?;
            return Err(RepositoryImportError::AttemptNotActive);
        }
    }
    let manifest = load_manifest(&transaction, repository_id, attempt_id).await?;
    transaction.commit().await?;
    Ok(manifest)
}

/// Terminally fails an actor-owned sealed import after deterministic validation failure.
///
/// # Errors
///
/// Returns a typed rejection when the repository, actor, or attempt lifecycle does not match,
/// or when persistence fails.
pub async fn fail_sealed_repository_import(
    client: &mut Client,
    actor_id: Uuid,
    repository_id: Uuid,
    attempt_id: Uuid,
) -> Result<(), RepositoryImportError> {
    let transaction = client.transaction().await?;
    lock_writable_repository(&transaction, actor_id, repository_id).await?;
    let row = transaction
        .query_opt(
            "SELECT actor_id, state FROM publication_attempts \
             WHERE repository_id = $1 AND id = $2 AND attempt_kind = 'import' FOR UPDATE",
            &[&repository_id, &attempt_id],
        )
        .await?
        .ok_or(RepositoryImportError::AttemptNotFound)?;
    if row.try_get::<_, Uuid>(0)? != actor_id {
        transaction.rollback().await?;
        return Err(RepositoryImportError::PermissionDenied);
    }
    match row.try_get::<_, &str>(1)? {
        "sealed" => {
            transaction
                .execute(
                    "UPDATE publication_attempts SET state = 'failed', \
                     completed_at = CURRENT_TIMESTAMP, lease_expires_at = NULL \
                     WHERE repository_id = $1 AND id = $2 AND state = 'sealed'",
                    &[&repository_id, &attempt_id],
                )
                .await?;
        }
        "failed" => {}
        _ => {
            transaction.rollback().await?;
            return Err(RepositoryImportError::AttemptNotActive);
        }
    }
    transaction.commit().await?;
    Ok(())
}

async fn manifest_positions_match(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    attempt_id: Uuid,
    expected_segments: usize,
    expected_ref_pages: usize,
) -> Result<bool, RepositoryImportError> {
    let expected_segments =
        i64::try_from(expected_segments).map_err(|_| RepositoryImportError::IncompleteManifest)?;
    let expected_ref_pages =
        i64::try_from(expected_ref_pages).map_err(|_| RepositoryImportError::IncompleteManifest)?;
    let row = transaction
        .query_one(
            "SELECT COUNT(*), COALESCE(MAX(position), -1)::BIGINT FROM import_segments \
             WHERE repository_id = $1 AND import_attempt_id = $2",
            &[&repository_id, &attempt_id],
        )
        .await?;
    let segment_count = row.try_get::<_, i64>(0)?;
    let segment_max = row.try_get::<_, i64>(1)?;
    let row = transaction
        .query_one(
            "SELECT COUNT(*), COALESCE(MAX(position), -1)::BIGINT FROM import_ref_pages \
             WHERE repository_id = $1 AND import_attempt_id = $2",
            &[&repository_id, &attempt_id],
        )
        .await?;
    let ref_count = row.try_get::<_, i64>(0)?;
    let ref_max = row.try_get::<_, i64>(1)?;
    Ok(segment_count == expected_segments
        && segment_max + 1 == expected_segments
        && ref_count == expected_ref_pages
        && ref_max + 1 == expected_ref_pages)
}

async fn load_manifest(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    attempt_id: Uuid,
) -> Result<SealedRepositoryImport, RepositoryImportError> {
    let default_ref = transaction
        .query_one(
            "SELECT default_ref_name FROM repositories WHERE id = $1",
            &[&repository_id],
        )
        .await?
        .try_get::<_, String>(0)
        .map_err(RepositoryImportError::from)
        .and_then(|name| {
            GitRefName::new(name).map_err(|_| RepositoryImportError::InvalidStoredMetadata)
        })?;
    let segments = transaction
        .query(
            "SELECT segment_id, object_key, byte_length, checksum FROM import_segments \
             WHERE repository_id = $1 AND import_attempt_id = $2 ORDER BY position",
            &[&repository_id, &attempt_id],
        )
        .await?
        .into_iter()
        .map(|row| {
            Ok(SealedImportSegment {
                id: row.try_get(0)?,
                object_key: row.try_get(1)?,
                byte_length: u64::try_from(row.try_get::<_, i64>(2)?)
                    .map_err(|_| RepositoryImportError::InvalidStoredMetadata)?,
                checksum: row
                    .try_get::<_, &[u8]>(3)?
                    .try_into()
                    .map_err(|_| RepositoryImportError::InvalidStoredMetadata)?,
            })
        })
        .collect::<Result<Vec<_>, RepositoryImportError>>()?;
    let objects = transaction
        .query(
            "SELECT object_id, object_kind, segment_position, byte_offset, byte_length \
             FROM import_objects WHERE repository_id = $1 AND import_attempt_id = $2 \
             ORDER BY object_id",
            &[&repository_id, &attempt_id],
        )
        .await?
        .into_iter()
        .map(|row| object_from_row(&row))
        .collect::<Result<Vec<_>, RepositoryImportError>>()?;
    let refs = transaction
        .query(
            "SELECT name, object_id FROM import_refs \
             WHERE repository_id = $1 AND import_attempt_id = $2 ORDER BY name COLLATE \"C\"",
            &[&repository_id, &attempt_id],
        )
        .await?
        .into_iter()
        .map(|row| {
            Ok(ImportRef {
                name: GitRefName::new(row.try_get(0)?)
                    .map_err(|_| RepositoryImportError::InvalidStoredMetadata)?,
                object_id: git_id(row.try_get::<_, &[u8]>(1)?)?,
            })
        })
        .collect::<Result<Vec<_>, RepositoryImportError>>()?;
    Ok(SealedRepositoryImport {
        repository_id,
        attempt_id,
        default_ref,
        segments,
        objects,
        refs,
    })
}

fn object_from_row(row: &tokio_postgres::Row) -> Result<SealedImportObject, RepositoryImportError> {
    let kind = match row.try_get::<_, &str>(1)? {
        "blob" => GitObjectKind::Blob,
        "tree" => GitObjectKind::Tree,
        "commit" => GitObjectKind::Commit,
        "tag" => GitObjectKind::Tag,
        _ => return Err(RepositoryImportError::InvalidStoredMetadata),
    };
    Ok(SealedImportObject {
        id: git_id(row.try_get::<_, &[u8]>(0)?)?,
        kind,
        segment_position: u16::try_from(row.try_get::<_, i16>(2)?)
            .map_err(|_| RepositoryImportError::InvalidStoredMetadata)?,
        byte_offset: u64::try_from(row.try_get::<_, i64>(3)?)
            .map_err(|_| RepositoryImportError::InvalidStoredMetadata)?,
        byte_length: u64::try_from(row.try_get::<_, i64>(4)?)
            .map_err(|_| RepositoryImportError::InvalidStoredMetadata)?,
    })
}

fn git_id(bytes: &[u8]) -> Result<GitObjectId, RepositoryImportError> {
    bytes
        .try_into()
        .map(GitObjectId::from_sha1)
        .map_err(|_| RepositoryImportError::InvalidStoredMetadata)
}

/// Atomically publishes one already validated sealed import as generation one.
///
/// # Errors
///
/// Returns a typed rejection when the attempt is not actor-owned and sealed,
/// the repository is no longer empty, or the transaction cannot commit.
pub async fn publish_repository_import(
    client: &mut Client,
    actor_id: Uuid,
    repository_id: Uuid,
    attempt_id: Uuid,
) -> Result<i64, RepositoryImportError> {
    let transaction = client.transaction().await?;
    lock_writable_repository(&transaction, actor_id, repository_id).await?;
    let row = transaction
        .query_opt(
            "SELECT actor_id, state FROM publication_attempts \
             WHERE repository_id = $1 AND id = $2 AND attempt_kind = 'import' FOR UPDATE",
            &[&repository_id, &attempt_id],
        )
        .await?
        .ok_or(RepositoryImportError::AttemptNotFound)?;
    if row.try_get::<_, Uuid>(0)? != actor_id {
        transaction.rollback().await?;
        return Err(RepositoryImportError::PermissionDenied);
    }
    if row.try_get::<_, &str>(1)? == "published" {
        let generation = transaction
            .query_one(
                "SELECT generation FROM publication_generations \
                 WHERE repository_id = $1 AND publication_attempt_id = $2",
                &[&repository_id, &attempt_id],
            )
            .await?
            .try_get(0)?;
        transaction.commit().await?;
        return Ok(generation);
    }
    if row.try_get::<_, &str>(1)? != "sealed"
        || repository_has_published_state(&transaction, repository_id).await?
    {
        transaction.rollback().await?;
        return Err(RepositoryImportError::AttemptNotActive);
    }
    transaction
        .execute(
            "UPDATE publication_attempts SET state = 'published', \
             completed_at = CURRENT_TIMESTAMP, lease_expires_at = NULL \
             WHERE repository_id = $1 AND id = $2",
            &[&repository_id, &attempt_id],
        )
        .await?;
    let generation = 1_i64;
    transaction
        .execute(
            "INSERT INTO publication_generations \
             (repository_id, generation, publication_attempt_id) VALUES ($1, $2, $3)",
            &[&repository_id, &generation, &attempt_id],
        )
        .await?;
    publish_catalog(
        &transaction,
        repository_id,
        attempt_id,
        generation,
        actor_id,
    )
    .await?;
    transaction.commit().await?;
    Ok(generation)
}

async fn publish_catalog(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    attempt_id: Uuid,
    generation: i64,
    actor_id: Uuid,
) -> Result<(), RepositoryImportError> {
    transaction
        .execute(
            "INSERT INTO segments \
             (repository_id, id, generation, publication_attempt_id, object_key, \
              format_version, byte_length, checksum) \
             SELECT repository_id, segment_id, $3, import_attempt_id, object_key, \
                    format_version, byte_length, checksum \
             FROM import_segments WHERE repository_id = $1 AND import_attempt_id = $2",
            &[&repository_id, &attempt_id, &generation],
        )
        .await?;
    transaction
        .execute(
            "INSERT INTO object_locations \
             (repository_id, object_format, object_id, segment_id, byte_offset, \
              byte_length, object_kind) \
             SELECT object.repository_id, object.object_format, object.object_id, \
                    segment.segment_id, object.byte_offset, object.byte_length, object.object_kind \
             FROM import_objects AS object JOIN import_segments AS segment \
               ON segment.repository_id = object.repository_id \
              AND segment.import_attempt_id = object.import_attempt_id \
              AND segment.position = object.segment_position \
             WHERE object.repository_id = $1 AND object.import_attempt_id = $2",
            &[&repository_id, &attempt_id],
        )
        .await?;
    transaction
        .execute(
            "INSERT INTO repository_refs \
             (repository_id, name, object_format, object_id, generation) \
             SELECT repository_id, name, object_format, object_id, $3 \
             FROM import_refs WHERE repository_id = $1 AND import_attempt_id = $2",
            &[&repository_id, &attempt_id, &generation],
        )
        .await?;
    transaction
        .execute(
            "INSERT INTO publication_receipts \
             (repository_id, generation, publication_attempt_id, actor_id) \
             VALUES ($1, $2, $3, $4)",
            &[&repository_id, &generation, &attempt_id, &actor_id],
        )
        .await?;
    transaction
        .execute(
            "INSERT INTO publication_receipt_refs \
             (repository_id, publication_attempt_id, name, previous_object_id, new_object_id) \
             SELECT repository_id, import_attempt_id, name, NULL, object_id \
             FROM import_refs WHERE repository_id = $1 AND import_attempt_id = $2",
            &[&repository_id, &attempt_id],
        )
        .await?;
    record_accepted_audit_event(
        transaction,
        &AcceptedRepositoryAudit {
            repository_id,
            actor_id,
            operation: forge_core::RepositoryAuditOperation::ImportRepository,
            target: "refs",
            idempotency_key: Some(attempt_id),
        },
    )
    .await?;
    Ok(())
}
