use forge_core::{MAX_IMPORT_REF_PAGES, MAX_IMPORT_REFS_PER_PAGE};
use tokio_postgres::{Client, Transaction};
use uuid::Uuid;

use super::{
    ImportRef, ImportRefPageReceipt, RepositoryImportError, StageImportRefPage,
    import_ref_page_checksum, load_ref_page_receipt, lock_active_import,
    repository_has_published_state, validate_maximum,
};

/// Stages one canonical page of final refs and returns its idempotent receipt.
///
/// # Errors
///
/// Returns a typed rejection for invalid, conflicting, unauthorized, expired,
/// or non-empty import state, or the database error that aborts staging.
pub async fn stage_import_ref_page(
    client: &mut Client,
    command: &StageImportRefPage<'_>,
) -> Result<ImportRefPageReceipt, RepositoryImportError> {
    validate_ref_page(command.position, command.checksum, command.refs)?;
    let transaction = client.transaction().await?;
    lock_active_import(
        &transaction,
        command.actor_id,
        command.repository_id,
        command.attempt_id,
    )
    .await?;
    if repository_has_published_state(&transaction, command.repository_id).await? {
        transaction.rollback().await?;
        return Err(RepositoryImportError::RepositoryNotEmpty);
    }
    if let Some(receipt) = load_ref_page_receipt(
        &transaction,
        command.repository_id,
        command.attempt_id,
        command.position,
    )
    .await?
    {
        if receipt.checksum == command.checksum {
            transaction.commit().await?;
            return Ok(receipt);
        }
        transaction.rollback().await?;
        return Err(RepositoryImportError::ItemConflict);
    }
    enforce_ref_page_order(
        &transaction,
        command.repository_id,
        command.attempt_id,
        command.position,
        command.refs,
    )
    .await?;
    let receipt = insert_ref_page(&transaction, command).await?;
    transaction.commit().await?;
    Ok(receipt)
}

async fn insert_ref_page(
    transaction: &Transaction<'_>,
    command: &StageImportRefPage<'_>,
) -> Result<ImportRefPageReceipt, RepositoryImportError> {
    let database_position = i16::try_from(command.position)
        .map_err(|_| RepositoryImportError::InvalidStoredMetadata)?;
    let ref_count = i16::try_from(command.refs.len())
        .map_err(|_| RepositoryImportError::InvalidStoredMetadata)?;
    transaction
        .execute(
            "INSERT INTO import_ref_pages \
             (repository_id, import_attempt_id, position, checksum, ref_count) \
             VALUES ($1, $2, $3, $4, $5)",
            &[
                &command.repository_id,
                &command.attempt_id,
                &database_position,
                &command.checksum.as_slice(),
                &ref_count,
            ],
        )
        .await?;
    let names = command
        .refs
        .iter()
        .map(|import_ref| import_ref.name.as_str())
        .collect::<Vec<_>>();
    let object_ids = command
        .refs
        .iter()
        .map(|import_ref| import_ref.object_id.as_bytes().as_slice())
        .collect::<Vec<_>>();
    transaction
        .execute(
            "INSERT INTO import_refs \
             (repository_id, import_attempt_id, page_position, name, object_format, object_id) \
             SELECT $1, $2, $3, name, 'sha1', object_id \
             FROM UNNEST($4::TEXT[], $5::BYTEA[]) AS refs(name, object_id)",
            &[
                &command.repository_id,
                &command.attempt_id,
                &database_position,
                &names,
                &object_ids,
            ],
        )
        .await?;
    let receipt = ImportRefPageReceipt {
        position: command.position,
        checksum: command.checksum,
        ref_count: command.refs.len(),
    };
    Ok(receipt)
}

fn validate_ref_page(
    position: u16,
    checksum: [u8; 32],
    refs: &[ImportRef],
) -> Result<(), RepositoryImportError> {
    validate_maximum(
        "ref page position",
        u64::from(position),
        u64::try_from(MAX_IMPORT_REF_PAGES - 1).unwrap_or(u64::MAX),
    )?;
    if refs.is_empty() {
        return Err(RepositoryImportError::LimitExceeded {
            field: "ref page count",
            actual: 0,
            maximum: u64::try_from(MAX_IMPORT_REFS_PER_PAGE).unwrap_or(u64::MAX),
        });
    }
    validate_maximum(
        "ref page count",
        u64::try_from(refs.len()).unwrap_or(u64::MAX),
        u64::try_from(MAX_IMPORT_REFS_PER_PAGE).unwrap_or(u64::MAX),
    )?;
    if import_ref_page_checksum(refs) != checksum {
        return Err(RepositoryImportError::ChecksumMismatch);
    }
    let canonical = refs.iter().all(|import_ref| {
        let name = import_ref.name.as_str();
        name.starts_with("refs/heads/") || name.starts_with("refs/tags/")
    }) && refs
        .windows(2)
        .all(|pair| pair[0].name.as_str() < pair[1].name.as_str());
    if canonical {
        Ok(())
    } else {
        Err(RepositoryImportError::InvalidRefPage)
    }
}

async fn enforce_ref_page_order(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    attempt_id: Uuid,
    position: u16,
    refs: &[ImportRef],
) -> Result<(), RepositoryImportError> {
    let position =
        i16::try_from(position).map_err(|_| RepositoryImportError::InvalidStoredMetadata)?;
    let row = transaction
        .query_one(
            "SELECT MAX(name COLLATE \"C\") FILTER (WHERE page_position < $3), \
                    MIN(name COLLATE \"C\") FILTER (WHERE page_position > $3) \
             FROM import_refs \
             WHERE repository_id = $1 AND import_attempt_id = $2",
            &[&repository_id, &attempt_id, &position],
        )
        .await?;
    let lower: Option<&str> = row.try_get(0)?;
    let upper: Option<&str> = row.try_get(1)?;
    let ordered = lower.is_none_or(|name| name < refs[0].name.as_str())
        && upper.is_none_or(|name| refs[refs.len() - 1].name.as_str() < name);
    if ordered {
        Ok(())
    } else {
        Err(RepositoryImportError::InvalidRefPage)
    }
}
