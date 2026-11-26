//! Repository branch-list query-plan integration test.

use std::error::Error;

use crate::{
    repository_access::{REPOSITORY_ID, seed_access, seed_default_head},
    support::TestDatabase,
};
use forge_postgres::migrate;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

#[test]
fn branch_discovery_uses_the_bounded_canonical_order_index() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(branch_discovery_plan_contract())
}

async fn branch_discovery_plan_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    let client = database.client()?;
    client
        .execute(
            "ALTER TABLE repository_refs ALTER COLUMN name TYPE TEXT COLLATE \"en-x-icu\"",
            &[],
        )
        .await?;
    seed_access(client).await?;
    seed_default_head(client).await?;
    client
        .execute(
            "INSERT INTO repository_refs \
             (repository_id, name, object_format, object_id, generation) \
             SELECT $1, 'refs/heads/branch-' || lpad(series::TEXT, 5, '0'), \
                    'sha1', $2, 1 \
             FROM generate_series(0, 65534) AS series",
            &[&REPOSITORY_ID, &&[0x11_u8; 20][..]],
        )
        .await?;
    client.execute("ANALYZE repository_refs", &[]).await?;

    assert_bounded_branch_plan(client, None).await?;
    assert_bounded_branch_plan(client, Some("refs/heads/branch-60000")).await?;
    database.close().await
}

async fn assert_bounded_branch_plan(
    client: &tokio_postgres::Client,
    after: Option<&str>,
) -> TestResult {
    let rows = client
        .query(
            "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) \
             SELECT name, object_id, generation FROM repository_refs \
             WHERE repository_id = $1 AND name LIKE 'refs/heads/%' \
               AND ($2::TEXT IS NULL OR name COLLATE \"C\" > $2) \
             ORDER BY name COLLATE \"C\" LIMIT 101",
            &[&REPOSITORY_ID, &after],
        )
        .await?;
    let plan = rows
        .iter()
        .map(|row| row.get::<_, &str>(0))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        plan.lines().any(|line| {
            line.contains("using repository_refs_branch_name_c_idx")
                && line.contains("actual rows=101 loops=1")
        }),
        "branch page did not stop after an ordered index scan:\n{plan}"
    );
    Ok(())
}
