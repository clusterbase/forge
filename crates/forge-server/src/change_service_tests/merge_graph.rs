use super::*;
use crate::{change_service::merge_objects::load_graph, storage::ImmutableStore};
use forge_objects::ObjectStoreError;
use std::{
    io::Write as _,
    ops::Range,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

#[derive(Default)]
struct ObservedStore {
    inner: MemoryStore,
    active: AtomicUsize,
    peak: AtomicUsize,
    hold: AtomicBool,
    started: tokio::sync::Notify,
}
struct ActiveRead<'a>(&'a AtomicUsize);
impl Drop for ActiveRead<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}
impl ImmutableStore for ObservedStore {
    async fn create(&self, key: &str, bytes: Vec<u8>) -> Result<[u8; 32], ObjectStoreError> {
        self.inner.create(key, bytes).await
    }
    async fn read(&self, key: &str, maximum: usize) -> Result<Vec<u8>, ObjectStoreError> {
        self.inner.read(key, maximum).await
    }
    async fn read_range(&self, key: &str, range: Range<u64>) -> Result<Vec<u8>, ObjectStoreError> {
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        let _guard = ActiveRead(&self.active);
        self.peak.fetch_max(active, Ordering::SeqCst);
        if self.hold.load(Ordering::SeqCst) && active == 8 {
            self.started.notify_one();
        }
        if self.hold.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        tokio::task::yield_now().await;
        self.inner.read_range(key, range).await
    }
}

#[test]
fn merge_graph_batches_shared_frontiers_and_overlaps_cold_reads() -> TestResult {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(contract())
}

async fn contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_merge_repository(&database).await?;
    let mut store = ObservedStore::default();
    let mut objects = Vec::new();
    let mut tree = Vec::new();
    for i in 0..600 {
        let blob = GitObject::new(GitObjectKind::Blob, format!("blob {i}").into_bytes())?;
        tree.extend_from_slice(format!("100644 file-{i:04}\0").as_bytes());
        tree.extend_from_slice(blob.id().as_bytes());
        objects.push(blob);
    }
    let tree = GitObject::new(GitObjectKind::Tree, tree)?;
    let commit = GitObject::new(GitObjectKind::Commit, format!("tree {}\nauthor Forge <forge@example.com> 1 +0000\ncommitter Forge <forge@example.com> 1 +0000\n\nroot\n", tree.id()).into_bytes())?;
    let root = *commit.id();
    objects.extend([tree, commit]);
    publish_commit_graph(&mut database, &store.inner, objects, root, root).await?;
    let cache = tempfile::tempdir()?;
    let reader = ObjectReader::new(cache.path(), 1_024 * 1_024, 0)?;
    database
        .client()?
        .batch_execute("SET log_statement = 'all'")
        .await?;
    measure_serial_baseline(&database, &store, root).await?;
    store.peak.store(0, Ordering::SeqCst);
    for warm in [false, true] {
        let queries = metadata_queries(&database)?;
        let reads = store.inner.range_read_count();
        let start = std::time::Instant::now();
        let graph = load_graph(
            database.client()?,
            &store,
            &reader,
            REPOSITORY_ID,
            [root, root],
        )
        .await?;
        assert_eq!(graph.len(), 602);
        let elapsed = start.elapsed();
        assert_eq!(metadata_queries(&database)? - queries, 5);
        assert_eq!(
            store.inner.range_read_count() - reads,
            if warm { 0 } else { 602 }
        );
        writeln!(
            std::io::stderr(),
            "warm={warm} elapsed={:?} reads={} peak={}",
            elapsed,
            store.inner.range_read_count() - reads,
            store.peak.load(Ordering::SeqCst)
        )?;
    }
    assert_eq!(store.peak.load(Ordering::SeqCst), 8);
    assert_eq!(store.active.load(Ordering::SeqCst), 0);
    prove_failures(&database, &mut store, &reader, root).await?;
    database.close().await
}

async fn prove_failures(
    database: &TestDatabase,
    store: &mut ObservedStore,
    reader: &ObjectReader,
    root: forge_core::GitObjectId,
) -> TestResult {
    prove_publication_membership(database, store, reader, root).await?;
    let uncached_directory = tempfile::tempdir()?;
    let uncached = ObjectReader::new(uncached_directory.path(), 0, 0)?;
    prove_storage_failures(database, store, &uncached, root).await?;
    // Hold only the blob frontier, then cancel with all eight futures live.
    let roots_cache = tempfile::tempdir()?;
    let roots_reader = ObjectReader::new(roots_cache.path(), 1_024 * 1_024, 0)?;
    roots_reader
        .read_published_from(database.client()?, store, REPOSITORY_ID, root)
        .await?;
    let root_body = reader
        .read_git_object_from(database.client()?, store, REPOSITORY_ID, root)
        .await?;
    let tree_id = root_body.references()[0].id();
    roots_reader
        .read_published_from(database.client()?, store, REPOSITORY_ID, tree_id)
        .await?;
    prove_storage_failures(database, store, &roots_reader, root).await?;
    prove_cancellation(database, store, &roots_reader, root).await?;
    // Valid individual catalog lengths, but the frontier exceeds the aggregate
    // budget. Reject before allocating or fetching any of those bodies.
    database.client()?.batch_execute("UPDATE segments SET byte_length = 67108864; UPDATE object_locations SET byte_offset = 0, byte_length = 8388608 WHERE object_kind = 'blob'").await?;
    let before = store.inner.range_read_count();
    let error = load_graph(
        database.client()?,
        store,
        &roots_reader,
        REPOSITORY_ID,
        [root, root],
    )
    .await
    .err()
    .ok_or("oversized graph accepted")?;
    assert_eq!(error.code(), Code::ResourceExhausted);
    assert_eq!(store.inner.range_read_count(), before);
    prove_object_limit(database, store, &uncached, root).await?;
    Ok(())
}

fn metadata_queries(database: &TestDatabase) -> TestResult<usize> {
    let output = std::process::Command::new("docker")
        .args([
            "compose",
            "-f",
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../forge-postgres/tests/docker-compose.yaml"
            ),
            "--project-name",
            database.project(),
            "logs",
            "--no-color",
            "postgres",
        ])
        .output()?;
    assert!(output.status.success());
    Ok(String::from_utf8(output.stdout)?
        .lines()
        .filter(|line| line.contains("execute ") && line.contains("FROM object_locations AS ol"))
        .count())
}

async fn prove_object_limit(
    database: &TestDatabase,
    store: &ObservedStore,
    reader: &ObjectReader,
    root: forge_core::GitObjectId,
) -> TestResult {
    let mut body = Vec::new();
    for i in 0..forge_core::MAX_SEGMENT_OBJECTS {
        body.extend_from_slice(format!("100644 file-{i:05}\0").as_bytes());
        let mut id = [0u8; 20];
        id[..8].copy_from_slice(&(i as u64).to_be_bytes());
        body.extend_from_slice(&id);
    }
    let malicious = GitObject::new(GitObjectKind::Tree, body)?;
    // Inject a hash-valid but malicious catalog graph, bypassing publication's
    // graph checks. The loader must bound discovery before querying children.
    store
        .create("malicious-graph", malicious.data().to_vec())
        .await?;
    let length = i64::try_from(malicious.data().len())?;
    database
        .client()?
        .batch_execute("DELETE FROM repository_refs")
        .await?;
    database
        .client()?
        .execute(
            "UPDATE segments SET object_key = 'malicious-graph', byte_length = $1",
            &[&length],
        )
        .await?;
    database.client()?.execute("UPDATE object_locations SET object_id = $1, object_kind = 'tree', byte_offset = 0, byte_length = $2 WHERE object_id = $3", &[&malicious.id().as_bytes().as_slice(), &length, &root.as_bytes().as_slice()]).await?;
    let before = store.inner.range_read_count();
    let error = load_graph(
        database.client()?,
        store,
        reader,
        REPOSITORY_ID,
        [*malicious.id(), *malicious.id()],
    )
    .await
    .err()
    .ok_or("oversized graph accepted")?;
    assert_eq!(error.code(), Code::ResourceExhausted);
    assert_eq!(store.inner.range_read_count() - before, 1);
    assert_eq!(store.active.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn merge_graph_counts_shared_ancestors_once() -> TestResult {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let mut database = TestDatabase::start(&[]).await?;
            migrate(database.client_mut()?).await?;
            seed_merge_repository(&database).await?;
            let graph = commit_graph()?;
            let root = graph.oversized_head_id;
            let store = MemoryStore::default();
            publish_commit_graph(
                &mut database,
                &store,
                graph.objects,
                graph.base_id,
                graph.head_id,
            )
            .await?;
            let directory = tempfile::tempdir()?;
            let reader = ObjectReader::new(directory.path(), 0, 0)?;
            let objects = load_graph(
                database.client()?,
                &store,
                &reader,
                REPOSITORY_ID,
                [root, root],
            )
            .await?;
            assert_eq!(objects.len(), 3);
            assert_eq!(store.range_read_count(), 3);
            database.close().await
        })
}

async fn prove_cancellation(
    database: &TestDatabase,
    store: &ObservedStore,
    reader: &ObjectReader,
    root: forge_core::GitObjectId,
) -> TestResult {
    store.hold.store(true, Ordering::SeqCst);
    let mut loading = Box::pin(load_graph(
        database.client()?,
        store,
        reader,
        REPOSITORY_ID,
        [root, root],
    ));
    tokio::select! {
        _result = &mut loading => return Err("unexpected graph completion".into()),
        () = store.started.notified() => {}
    }
    assert_eq!(store.active.load(Ordering::SeqCst), 8);
    drop(loading);
    assert_eq!(store.active.load(Ordering::SeqCst), 0);
    store.hold.store(false, Ordering::SeqCst);
    Ok(())
}

async fn prove_publication_membership(
    database: &TestDatabase,
    store: &ObservedStore,
    reader: &ObjectReader,
    root: forge_core::GitObjectId,
) -> TestResult {
    // Cached bodies never substitute for repository-scoped publication.
    assert!(
        load_graph(
            database.client()?,
            store,
            reader,
            Uuid::new_v4(),
            [root, root]
        )
        .await
        .is_err()
    );
    database.client()?.batch_execute("BEGIN; DELETE FROM object_locations WHERE object_id = (SELECT object_id FROM object_locations WHERE object_kind = 'blob' LIMIT 1)").await?;
    let result = load_graph(
        database.client()?,
        store,
        reader,
        REPOSITORY_ID,
        [root, root],
    )
    .await;
    database.client()?.batch_execute("ROLLBACK").await?;
    assert!(result.is_err(), "warm cache accepted an unpublished object");
    Ok(())
}

// Test-only serial reference path makes the query and timing comparison
// reproducible against exactly the same published fixture and cache settings.
async fn measure_serial_baseline(
    database: &TestDatabase,
    store: &ObservedStore,
    root: forge_core::GitObjectId,
) -> TestResult {
    let directory = tempfile::tempdir()?;
    let reader = ObjectReader::new(directory.path(), 1_024 * 1_024, 0)?;
    for warm in [false, true] {
        let queries = metadata_queries(database)?;
        let reads = store.inner.range_read_count();
        let start = std::time::Instant::now();
        let mut pending = vec![root, root];
        let mut seen = std::collections::HashSet::new();
        let mut objects = Vec::new();
        while let Some(id) = pending.pop() {
            if !seen.insert(id) {
                continue;
            }
            let object = reader
                .read_git_object_from(database.client()?, store, REPOSITORY_ID, id)
                .await?;
            pending.extend(object.references().iter().map(|reference| reference.id()));
            objects.push(object);
        }
        let elapsed = start.elapsed();
        assert_eq!(objects.len(), 602);
        assert_eq!(metadata_queries(database)? - queries, 602);
        assert_eq!(
            store.inner.range_read_count() - reads,
            if warm { 0 } else { 602 }
        );
        assert_eq!(store.peak.load(Ordering::SeqCst), 1);
        writeln!(
            std::io::stderr(),
            "serial warm={warm} elapsed={elapsed:?} queries=602 reads={} peak=1",
            store.inner.range_read_count() - reads
        )?;
    }
    Ok(())
}

async fn prove_storage_failures(
    database: &TestDatabase,
    store: &mut ObservedStore,
    reader: &ObjectReader,
    root: forge_core::GitObjectId,
) -> TestResult {
    for fault in [StoreFault::Read, StoreFault::CorruptRead] {
        store.inner = store.inner.faulted(fault);
        assert!(
            load_graph(
                database.client()?,
                store,
                reader,
                REPOSITORY_ID,
                [root, root]
            )
            .await
            .is_err()
        );
        assert_eq!(store.active.load(Ordering::SeqCst), 0);
    }
    store.inner = store.inner.faulted(StoreFault::None);
    Ok(())
}
