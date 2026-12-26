// Publication-state schema integration tests.

use std::{error::Error, io};

use crate::support::{TestDatabase, insert_test_repository};
use forge_postgres::{MigrationError, migrate};
use tokio_postgres::{Client, Error as PostgresError, error::SqlState};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

const REPOSITORY_ID: &str = "10000000-0000-0000-0000-000000000001";
const ATTEMPT_ID: &str = "20000000-0000-0000-0000-000000000001";
const SECOND_ATTEMPT_ID: &str = "20000000-0000-0000-0000-000000000004";
const SEGMENT_ID: &str = "30000000-0000-0000-0000-000000000001";

#[test]
fn publication_schema_enforces_durability_constraints() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(schema_contract())
}

async fn schema_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    migrate(database.client_mut()?).await?;
    let client = database.client()?;

    let migration_count = client
        .query_one("SELECT COUNT(*) FROM forge_schema_migrations", &[])
        .await?;
    assert_eq!(migration_count.try_get::<_, i64>(0)?, 33);
    let migration_versions = client
        .query(
            "SELECT version FROM forge_schema_migrations ORDER BY version",
            &[],
        )
        .await?
        .into_iter()
        .map(|row| row.try_get::<_, i64>(0))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(migration_versions, (1_i64..=33).collect::<Vec<_>>());
    let review_table = client
        .query_one("SELECT to_regclass('change_reviews')::TEXT", &[])
        .await?;
    assert_eq!(
        review_table.try_get::<_, Option<&str>>(0)?,
        Some("change_reviews")
    );
    let slice_table = client
        .query_one("SELECT to_regclass('change_slices')::TEXT", &[])
        .await?;
    assert_eq!(
        slice_table.try_get::<_, Option<&str>>(0)?,
        Some("change_slices")
    );
    let protected_ref_table = client
        .query_one("SELECT to_regclass('protected_refs')::TEXT", &[])
        .await?;
    assert_eq!(
        protected_ref_table.try_get::<_, Option<&str>>(0)?,
        Some("protected_refs")
    );
    let protected_ref_updates_table = client
        .query_one("SELECT to_regclass('protected_ref_updates')::TEXT", &[])
        .await?;
    assert_eq!(
        protected_ref_updates_table.try_get::<_, Option<&str>>(0)?,
        Some("protected_ref_updates")
    );
    let audit_table = client
        .query_one("SELECT to_regclass('repository_audit_events')::TEXT", &[])
        .await?;
    assert_eq!(
        audit_table.try_get::<_, Option<&str>>(0)?,
        Some("repository_audit_events")
    );
    for table in [
        "import_segments",
        "import_objects",
        "import_ref_pages",
        "import_refs",
    ] {
        let row = client
            .query_one("SELECT to_regclass($1)::TEXT", &[&table])
            .await?;
        assert_eq!(row.try_get::<_, Option<&str>>(0)?, Some(table));
    }
    prove_maintenance_indexes(client).await?;

    seed_publication(client).await?;
    prove_repository_constraints(client).await?;
    prove_protected_ref_constraints(client).await?;
    prove_publication_constraints(client).await?;
    prove_unknown_migration_is_rejected(&mut database).await?;
    prove_migration_drift_is_rejected(&mut database).await?;

    database.close().await
}

async fn prove_protected_ref_constraints(client: &Client) -> TestResult {
    client
        .execute(
            "INSERT INTO protected_refs (repository_id, ref_name, required_approvals) \
             VALUES ($1::TEXT::UUID, 'refs/heads/main', 1)",
            &[&REPOSITORY_ID],
        )
        .await?;
    let invalid_ref = client
        .execute(
            "INSERT INTO protected_refs (repository_id, ref_name, required_approvals) \
             VALUES ($1::TEXT::UUID, 'refs/tags/release', 1)",
            &[&REPOSITORY_ID],
        )
        .await;
    assert_constraint(
        invalid_ref,
        &SqlState::CHECK_VIOLATION,
        "protected_refs_ref_name_shape",
    )?;
    let invalid_approvals = client
        .execute(
            "INSERT INTO protected_refs (repository_id, ref_name, required_approvals) \
             VALUES ($1::TEXT::UUID, 'refs/heads/release', 0)",
            &[&REPOSITORY_ID],
        )
        .await;
    assert_constraint(
        invalid_approvals,
        &SqlState::CHECK_VIOLATION,
        "protected_refs_required_approvals",
    )
}

async fn prove_repository_constraints(client: &Client) -> TestResult {
    let invalid_default_ref = client
        .execute(
            "UPDATE repositories SET default_ref_name = 'refs/tags/not-a-branch' \
             WHERE id = $1::TEXT::UUID",
            &[&REPOSITORY_ID],
        )
        .await;
    assert_constraint(
        invalid_default_ref,
        &SqlState::CHECK_VIOLATION,
        "repositories_default_ref_name_shape",
    )
}

async fn prove_maintenance_indexes(client: &Client) -> TestResult {
    let rows = client
        .query(
            "SELECT indexname FROM pg_indexes \
             WHERE schemaname = 'public' AND indexname = ANY($1) ORDER BY indexname",
            &[&&[
                "change_reviews_change_sequence_idx",
                "issue_comments_issue_sequence_idx",
                "changes_open_head_ref_idx",
                "publication_attempts_active_lease_idx",
                "publication_uploads_quarantine_idx",
                "repository_audit_events_repository_sequence_idx",
                "repository_permissions_actor_repository_idx",
                "repository_refs_branch_name_c_idx",
            ][..]],
        )
        .await?;
    let names = rows
        .iter()
        .map(|row| row.try_get::<_, &str>(0))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(
        names,
        [
            "change_reviews_change_sequence_idx",
            "changes_open_head_ref_idx",
            "issue_comments_issue_sequence_idx",
            "publication_attempts_active_lease_idx",
            "publication_uploads_quarantine_idx",
            "repository_audit_events_repository_sequence_idx",
            "repository_permissions_actor_repository_idx",
            "repository_refs_branch_name_c_idx",
        ]
    );
    Ok(())
}

async fn seed_publication(client: &Client) -> TestResult {
    insert_test_repository(client, REPOSITORY_ID.parse()?).await?;
    client
        .execute(
            "INSERT INTO publication_attempts \
             (id, repository_id, state, upload_key_prefix, completed_at, command_checksum) \
             VALUES ($1::TEXT::UUID, $2::TEXT::UUID, 'published', \
             'uploads/a4/', CURRENT_TIMESTAMP, decode(repeat('00', 32), 'hex'))",
            &[&SECOND_ATTEMPT_ID, &REPOSITORY_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO publication_generations \
             (repository_id, generation, publication_attempt_id) \
             VALUES ($1::TEXT::UUID, 2, $2::TEXT::UUID)",
            &[&REPOSITORY_ID, &SECOND_ATTEMPT_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO publication_attempts \
             (id, repository_id, state, upload_key_prefix, completed_at, command_checksum) \
             VALUES ($1::TEXT::UUID, $2::TEXT::UUID, 'published', \
             'uploads/a1/', CURRENT_TIMESTAMP, decode(repeat('00', 32), 'hex'))",
            &[&ATTEMPT_ID, &REPOSITORY_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO publication_generations \
             (repository_id, generation, publication_attempt_id) \
             VALUES ($1::TEXT::UUID, 1, $2::TEXT::UUID)",
            &[&REPOSITORY_ID, &ATTEMPT_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO segments \
             (repository_id, id, generation, publication_attempt_id, object_key, \
              format_version, byte_length, checksum) \
             VALUES ($1::TEXT::UUID, $2::TEXT::UUID, 1, $3::TEXT::UUID, \
             'repositories/r1/segments/s1', 1, 1024, $4)",
            &[&REPOSITORY_ID, &SEGMENT_ID, &ATTEMPT_ID, &&[9_u8; 32][..]],
        )
        .await?;
    client
        .execute(
            "INSERT INTO object_locations \
             (repository_id, object_format, object_id, segment_id, byte_offset, \
              byte_length, object_kind) \
             VALUES ($1::TEXT::UUID, 'sha1', $2, $3::TEXT::UUID, 12, 24, 'blob')",
            &[&REPOSITORY_ID, &&[1_u8; 20][..], &SEGMENT_ID],
        )
        .await?;
    for object_id in [
        &[2_u8; 20][..],
        &[3_u8; 20][..],
        &[4_u8; 20][..],
        &[5_u8; 20][..],
    ] {
        client
            .execute(
                "INSERT INTO object_locations \
                 (repository_id, object_format, object_id, segment_id, byte_offset, \
                  byte_length, object_kind) \
                 VALUES ($1::TEXT::UUID, 'sha1', $2, $3::TEXT::UUID, 36, 24, 'commit')",
                &[&REPOSITORY_ID, &object_id, &SEGMENT_ID],
            )
            .await?;
    }
    seed_ref(client).await?;
    Ok(())
}

async fn seed_ref(client: &Client) -> Result<(), PostgresError> {
    client
        .execute(
            "INSERT INTO repository_refs \
             (repository_id, name, object_format, object_id, generation) \
             VALUES ($1::TEXT::UUID, 'refs/heads/main', 'sha1', $2, 1)",
            &[&REPOSITORY_ID, &&[2_u8; 20][..]],
        )
        .await?;
    Ok(())
}

async fn prove_publication_constraints(client: &Client) -> TestResult {
    let duplicate_generation = client
        .execute(
            "INSERT INTO publication_generations \
             (repository_id, generation, publication_attempt_id) \
             VALUES ($1::TEXT::UUID, 1, $2::TEXT::UUID)",
            &[&REPOSITORY_ID, &ATTEMPT_ID],
        )
        .await;
    assert_constraint(
        duplicate_generation,
        &SqlState::UNIQUE_VIOLATION,
        "publication_generations_identity",
    )?;

    let unfinished_terminal_attempt = client
        .execute(
            "INSERT INTO publication_attempts \
             (id, repository_id, state, upload_key_prefix, command_checksum) \
             VALUES ('20000000-0000-0000-0000-000000000002', \
             $1::TEXT::UUID, 'published', 'uploads/a2/', decode(repeat('00', 32), 'hex'))",
            &[&REPOSITORY_ID],
        )
        .await;
    assert_constraint(
        unfinished_terminal_attempt,
        &SqlState::CHECK_VIOLATION,
        "publication_attempts_state_completion",
    )?;

    client
        .execute(
            "INSERT INTO publication_attempts \
             (id, repository_id, state, upload_key_prefix, command_checksum, lease_expires_at) \
             VALUES ('20000000-0000-0000-0000-000000000003', \
             $1::TEXT::UUID, 'active', 'uploads/a3/', \
             decode(repeat('00', 32), 'hex'), CURRENT_TIMESTAMP + INTERVAL '5 minutes')",
            &[&REPOSITORY_ID],
        )
        .await?;
    let active_generation = client
        .execute(
            "INSERT INTO publication_generations \
             (repository_id, generation, publication_attempt_id) \
             VALUES ($1::TEXT::UUID, 3, \
             '20000000-0000-0000-0000-000000000003')",
            &[&REPOSITORY_ID],
        )
        .await;
    assert_constraint(
        active_generation,
        &SqlState::FOREIGN_KEY_VIOLATION,
        "publication_generations_published_attempt",
    )?;

    let malformed_object_id = client
        .execute(
            "INSERT INTO object_locations \
             (repository_id, object_format, object_id, segment_id, byte_offset, \
              byte_length, object_kind) \
             VALUES ($1::TEXT::UUID, 'sha1', $2, $3::TEXT::UUID, 0, 1, 'blob')",
            &[&REPOSITORY_ID, &&[4_u8; 19][..], &SEGMENT_ID],
        )
        .await;
    assert_constraint(
        malformed_object_id,
        &SqlState::CHECK_VIOLATION,
        "object_locations_object_id_shape",
    )?;

    prove_ref_constraints(client).await?;
    Ok(())
}

async fn prove_ref_constraints(client: &Client) -> TestResult {
    let unknown_generation = client
        .execute(
            "UPDATE repository_refs SET generation = 99 \
             WHERE repository_id = $1::TEXT::UUID AND name = 'refs/heads/main'",
            &[&REPOSITORY_ID],
        )
        .await;
    assert_constraint(
        unknown_generation,
        &SqlState::FOREIGN_KEY_VIOLATION,
        "repository_refs_generation",
    )?;

    let missing_object = client
        .execute(
            "UPDATE repository_refs SET object_id = $2 \
             WHERE repository_id = $1::TEXT::UUID AND name = 'refs/heads/main'",
            &[&REPOSITORY_ID, &&[9_u8; 20][..]],
        )
        .await;
    assert_constraint(
        missing_object,
        &SqlState::FOREIGN_KEY_VIOLATION,
        "repository_refs_object_location",
    )?;
    Ok(())
}

async fn prove_migration_drift_is_rejected(database: &mut TestDatabase) -> TestResult {
    database
        .client()?
        .execute(
            "UPDATE forge_schema_migrations SET checksum = $1 WHERE version = 1",
            &[&&[0_u8; 32][..]],
        )
        .await?;
    let result = migrate(database.client_mut()?).await;
    assert!(matches!(result, Err(MigrationError::Drift { version: 1 })));
    Ok(())
}

async fn prove_unknown_migration_is_rejected(database: &mut TestDatabase) -> TestResult {
    database
        .client()?
        .execute(
            "INSERT INTO forge_schema_migrations (version, name, checksum)
             VALUES (999, 'unknown', $1)",
            &[&&[0_u8; 32][..]],
        )
        .await?;
    let result = migrate(database.client_mut()?).await;
    assert!(matches!(
        result,
        Err(MigrationError::Drift { version: 999 })
    ));
    database
        .client()?
        .execute(
            "DELETE FROM forge_schema_migrations WHERE version = 999",
            &[],
        )
        .await?;
    Ok(())
}

fn assert_constraint<T>(
    result: Result<T, PostgresError>,
    sqlstate: &SqlState,
    constraint: &str,
) -> TestResult {
    let Err(error) = result else {
        return Err(io::Error::other(format!(
            "expected constraint {constraint} to reject the statement"
        ))
        .into());
    };
    let database_error = error
        .as_db_error()
        .ok_or_else(|| io::Error::other(format!("expected database error, received {error}")))?;
    assert_eq!(database_error.code(), sqlstate);
    assert_eq!(database_error.constraint(), Some(constraint));
    Ok(())
}
