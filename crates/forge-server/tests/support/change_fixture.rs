//! Database and identity fixtures for the change transport contract.

use std::error::Error;

use forge_core::{GitObjectId, GitObjectKind, GitRefName};
use forge_postgres::{
    ObjectPublication, PublishBatch, PublishRefUpdate, PublishSegment, protect_publication_upload,
    publish_batch,
};
use uuid::Uuid;

use super::{
    ACTOR_ID, BASE_COMMIT_ID, HEAD_COMMIT_ID, HYDRA_SUBJECT, REPOSITORY_ID, REVIEWER_ID,
    REVIEWER_SUBJECT, support::TestDatabase,
};

pub(super) async fn seed_repository(
    database: &mut TestDatabase,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    database
        .client()?
        .execute(
            "INSERT INTO actors (id, kind, handle) VALUES \
             ($1, 'human', 'alice'), ($2, 'human', 'reviewer')",
            &[&ACTOR_ID, &REVIEWER_ID],
        )
        .await?;
    database
        .client()?
        .execute(
            "INSERT INTO hydra_identities (subject, actor_id) VALUES ($1, $2)",
            &[&HYDRA_SUBJECT, &ACTOR_ID],
        )
        .await?;
    database
        .client()?
        .execute(
            "INSERT INTO hydra_identities (subject, actor_id) VALUES ($1, $2)",
            &[&REVIEWER_SUBJECT, &REVIEWER_ID],
        )
        .await?;
    database
        .client()?
        .execute(
            "INSERT INTO repositories (id, object_format, owner_actor_id, name) \
             VALUES ($1, 'sha1', $2, 'project')",
            &[&REPOSITORY_ID, &ACTOR_ID],
        )
        .await?;
    database
        .client()?
        .execute(
            "INSERT INTO repository_permissions (repository_id, actor_id, permission) VALUES \
             ($1, $2, 'write'), ($1, $3, 'read')",
            &[&REPOSITORY_ID, &ACTOR_ID, &REVIEWER_ID],
        )
        .await?;
    publish(database, "refs/heads/main", None, BASE_COMMIT_ID, 1).await?;
    publish(
        database,
        "refs/heads/feature/change",
        None,
        HEAD_COMMIT_ID,
        2,
    )
    .await?;
    database
        .client()?
        .execute(
            "INSERT INTO issues \
             (id, repository_id, number, author_actor_id, idempotency_key, title, body) \
             VALUES ($1, $2, 1, $3, $4, 'Issue', '')",
            &[&Uuid::new_v4(), &REPOSITORY_ID, &ACTOR_ID, &Uuid::new_v4()],
        )
        .await?;
    Ok(())
}

pub(super) async fn publish(
    database: &mut TestDatabase,
    ref_name: &str,
    expected_object_id: Option<GitObjectId>,
    commit_id: GitObjectId,
    marker: u8,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let attempt_id = Uuid::new_v4();
    let segment_id = Uuid::new_v4();
    let prefix = format!("repositories/{REPOSITORY_ID}/attempts/{attempt_id}/");
    database
        .client()?
        .execute(
            "INSERT INTO publication_attempts \
         (id, repository_id, state, upload_key_prefix, command_checksum, lease_expires_at) \
         VALUES ($1, $2, 'active', $3, decode(repeat('00', 32), 'hex'), \
                 CURRENT_TIMESTAMP + INTERVAL '5 minutes')",
            &[&attempt_id, &REPOSITORY_ID, &prefix],
        )
        .await?;
    let object_key = format!("{prefix}segments/{segment_id}");
    protect_publication_upload(database.client()?, REPOSITORY_ID, attempt_id, &object_key).await?;
    publish_batch(
        database.client_mut()?,
        &PublishBatch {
            repository_id: REPOSITORY_ID,
            attempt_id,
            receipt_actor_id: Some(ACTOR_ID),
            updates: vec![PublishRefUpdate {
                ref_name: GitRefName::new(ref_name.to_owned())?,
                expected_object_id,
                new_object_id: Some(commit_id),
            }],
            segment: PublishSegment {
                id: segment_id,
                object_key,
                format_version: 1,
                byte_length: 1_024,
                checksum: [marker; 32],
                objects: vec![ObjectPublication {
                    id: commit_id,
                    byte_offset: 128,
                    byte_length: 64,
                    kind: GitObjectKind::Commit,
                }],
            },
        },
    )
    .await?;
    Ok(())
}

pub(super) fn hydra_token(issuer: &str) -> Result<String, Box<dyn Error + Send + Sync>> {
    hydra_token_for(issuer, HYDRA_SUBJECT)
}

pub(super) fn hydra_token_for(
    issuer: &str,
    subject: &str,
) -> Result<String, Box<dyn Error + Send + Sync>> {
    super::hydra_token_support::hydra_token(issuer, subject)
}
