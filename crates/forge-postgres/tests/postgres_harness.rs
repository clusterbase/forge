//! `PostgreSQL` integration-test harness contract.

mod support;

use thiserror as _;

#[path = "cases/actor_identity.rs"]
mod actor_identity;
#[path = "cases/audit_history.rs"]
mod audit_history;
#[path = "cases/change_dependencies.rs"]
mod change_dependencies;
#[path = "cases/change_reviews.rs"]
mod change_reviews;
#[path = "cases/change_slices.rs"]
mod change_slices;
#[path = "cases/change_stacks.rs"]
mod change_stacks;
#[path = "cases/change_state.rs"]
mod change_state;
#[path = "cases/changes.rs"]
mod changes;
#[path = "cases/issue_comments.rs"]
mod issue_comments;
#[path = "cases/issues.rs"]
mod issues;
#[path = "cases/object_lookup.rs"]
mod object_lookup;
#[path = "cases/protected_ref_enforcement.rs"]
mod protected_ref_enforcement;
#[path = "cases/protected_refs.rs"]
mod protected_refs;
#[path = "cases/publication_attempt.rs"]
mod publication_attempt;
#[path = "cases/publication_receipt.rs"]
mod publication_receipt;
#[path = "cases/publication_ref_deletion.rs"]
mod publication_ref_deletion;
#[path = "cases/publication_schema.rs"]
mod publication_schema;
#[path = "cases/publication_transaction.rs"]
mod publication_transaction;
#[path = "cases/repository_access.rs"]
mod repository_access;
#[path = "cases/repository_branch_plan.rs"]
mod repository_branch_plan;
#[path = "cases/repository_credentials_migration.rs"]
mod repository_credentials_migration;
#[path = "cases/repository_events.rs"]
mod repository_events;
#[path = "cases/repository_identity_migration.rs"]
mod repository_identity_migration;
#[path = "cases/repository_import.rs"]
mod repository_import;

use std::error::Error;

use forge_core as _;
use forge_postgres as _;
use sha2 as _;
use support::TestDatabase;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

#[test]
fn starts_migrated_isolated_databases_and_removes_them() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    runtime.block_on(test_harness_contract())
}

#[expect(
    clippy::significant_drop_tightening,
    reason = "database slots remain held through each explicit Compose cleanup"
)]
async fn test_harness_contract() -> TestResult {
    let migrations = [include_str!("migrations/0001_create_probe.sql")];
    let first = TestDatabase::start(&migrations).await?;
    let second = TestDatabase::start(&migrations).await?;

    let table = first
        .client()?
        .query_one("SELECT to_regclass('migration_probe')::TEXT", &[])
        .await?;
    let table: Option<&str> = table.try_get(0)?;
    assert_eq!(table, Some("migration_probe"));

    first
        .client()?
        .execute("INSERT INTO migration_probe (id) VALUES (7)", &[])
        .await?;
    let second_rows = second
        .client()?
        .query_one("SELECT COUNT(*) FROM migration_probe", &[])
        .await?;
    let second_rows: i64 = second_rows.try_get(0)?;
    assert_eq!(second_rows, 0);

    let first_project = first.project().to_owned();
    let second_project = second.project().to_owned();
    first.close().await?;
    second.close().await?;

    assert_ne!(first_project, second_project);
    assert!(!TestDatabase::project_exists(&first_project)?);
    assert!(!TestDatabase::project_exists(&second_project)?);

    let dropped = TestDatabase::start(&migrations).await?;
    let dropped_project = dropped.project().to_owned();
    drop(dropped);
    assert!(!TestDatabase::project_exists(&dropped_project)?);
    Ok(())
}
