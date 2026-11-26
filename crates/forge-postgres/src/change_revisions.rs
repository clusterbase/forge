use tokio_postgres::{Error, Transaction};
use uuid::Uuid;

use crate::PublishRefUpdate;

/// Appends immutable revisions for open changes whose tracked base or head moved.
pub(crate) async fn append_change_revisions(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    updates: &[PublishRefUpdate],
    excluded_change_id: Option<Uuid>,
) -> Result<(), Error> {
    let ref_names = updates
        .iter()
        .map(|update| update.ref_name.as_str())
        .collect::<Vec<_>>();
    append_revisions(
        transaction,
        repository_id,
        &ref_names,
        excluded_change_id,
        None,
    )
    .await
}

/// Captures current published source for exactly one reopened change.
pub(crate) async fn refresh_change_revision(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    change_id: Uuid,
) -> Result<(), Error> {
    append_revisions(transaction, repository_id, &[], None, Some(change_id)).await
}

async fn append_revisions(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    ref_names: &[&str],
    excluded_change_id: Option<Uuid>,
    selected_change_id: Option<Uuid>,
) -> Result<(), Error> {
    transaction
        .execute(
            "WITH snapshots AS (
                 SELECT change.id AS change_id, change.repository_id,
                   COALESCE(change.requested_base_ref_name, repository.default_ref_name)
                     AS base_ref_name,
                   change.head_ref_name,
                   base.object_id AS base_commit_id, base.generation AS base_generation,
                   head.object_id AS head_commit_id, head.generation AS head_generation,
                   latest.number AS latest_number,
                   latest.base_commit_id AS latest_base_commit_id,
                   latest.head_commit_id AS latest_head_commit_id,
                   latest.base_ref_name AS latest_base_ref_name,
                   latest.head_ref_name AS latest_head_ref_name,
                   latest.base_generation AS latest_base_generation,
                   latest.head_generation AS latest_head_generation
                 FROM changes AS change
                 JOIN repositories AS repository ON repository.id = change.repository_id
                 JOIN repository_refs AS base
                   ON base.repository_id = change.repository_id
                  AND base.name = COALESCE(
                    change.requested_base_ref_name, repository.default_ref_name)
                 JOIN repository_refs AS head
                   ON head.repository_id = change.repository_id
                  AND head.name = change.head_ref_name
                 JOIN LATERAL (
                   SELECT revision.number, revision.base_commit_id, revision.head_commit_id,
                     revision.base_ref_name, revision.head_ref_name,
                     revision.base_generation, revision.head_generation
                   FROM change_revisions AS revision
                   WHERE revision.change_id = change.id
                   ORDER BY revision.number DESC LIMIT 1
                 ) AS latest ON TRUE
                 WHERE change.repository_id = $1 AND change.state = 'open'
                   AND ($3::UUID IS NULL OR change.id <> $3)
                   AND ($4::UUID IS NULL OR change.id = $4)
                   AND ($4::UUID IS NOT NULL OR change.head_ref_name = ANY($2) OR COALESCE(
                     change.requested_base_ref_name, repository.default_ref_name) = ANY($2))
             ), inserted AS (
                 INSERT INTO change_revisions
                   (change_id, repository_id, object_format, number,
                    base_ref_name, base_commit_id, base_generation,
                    head_ref_name, head_commit_id, head_generation)
                 SELECT change_id, repository_id, 'sha1', latest_number + 1,
                   base_ref_name, base_commit_id, base_generation,
                   head_ref_name, head_commit_id, head_generation
                 FROM snapshots WHERE latest_base_commit_id <> base_commit_id
                   OR latest_head_commit_id <> head_commit_id
                   OR ($4::UUID IS NOT NULL AND (
                     latest_base_ref_name <> base_ref_name OR latest_head_ref_name <> head_ref_name
                     OR latest_base_generation <> base_generation OR latest_head_generation <> head_generation))
                 RETURNING change_id
             )
             UPDATE changes SET updated_at = CURRENT_TIMESTAMP
             WHERE id IN (SELECT change_id FROM inserted)",
            &[
                &repository_id,
                &ref_names,
                &excluded_change_id,
                &selected_change_id,
            ],
        )
        .await?;
    Ok(())
}
