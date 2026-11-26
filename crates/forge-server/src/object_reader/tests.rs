use std::{
    error::Error,
    fs,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

use forge_objects::GitObject;

use super::*;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

const FIRST_REPOSITORY: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0701);
const SECOND_REPOSITORY: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0702);

#[test]
fn cache_loss_and_corruption_only_change_the_authoritative_read_count() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(cache_recovery_contract())
}

#[test]
fn invalid_authoritative_bytes_never_enter_a_cache() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(invalid_authority_contract())
}

#[test]
fn stale_reader_cannot_remove_a_repaired_disk_entry() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(stale_reader_contract())
}

#[test]
fn objects_larger_than_a_cache_tier_are_not_admitted() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(capacity_contract())
}

#[test]
fn empty_objects_still_consume_cache_capacity() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(empty_object_capacity_contract())
}

#[test]
fn empty_objects_verify_authority_once_before_caching() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(empty_object_read_contract())
}

#[test]
fn startup_refuses_to_delete_an_unmarked_directory() -> TestResult {
    let parent = tempfile::tempdir()?;
    let cache_directory = parent.path().join(CACHE_DIRECTORY_NAME);
    fs::create_dir(&cache_directory)?;
    let unrelated = cache_directory.join("unrelated");
    fs::write(&unrelated, b"keep me")?;

    assert!(ObjectReader::new(parent.path(), 1_024, 4_096).is_err());
    assert_eq!(fs::read(unrelated)?, b"keep me");
    Ok(())
}

#[test]
fn startup_recovers_an_empty_directory_left_before_marking() -> TestResult {
    let parent = tempfile::tempdir()?;
    fs::create_dir(parent.path().join(CACHE_DIRECTORY_NAME))?;

    let _reader = ObjectReader::new(parent.path(), 1_024, 4_096)?;
    assert_eq!(
        fs::read(
            parent
                .path()
                .join(CACHE_DIRECTORY_NAME)
                .join(CACHE_MARKER_NAME)
        )?,
        CACHE_MARKER_CONTENT
    );
    Ok(())
}

#[test]
fn cache_directory_has_one_live_owner() -> TestResult {
    let parent = tempfile::tempdir()?;
    let first = ObjectReader::new(parent.path(), 1_024, 4_096)?;

    assert!(ObjectReader::new(parent.path(), 1_024, 4_096).is_err());
    drop(first);
    let _replacement = ObjectReader::new(parent.path(), 1_024, 4_096)?;
    Ok(())
}

#[test]
fn authority_reads_the_catalog_range_once_before_caching() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(authority_range_contract())
}

#[test]
fn cleanup_failure_stops_further_disk_admission() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(cleanup_failure_contract())
}

#[test]
fn unadmitted_cache_file_is_removed_by_its_guard() -> TestResult {
    let parent = tempfile::tempdir()?;
    let path = parent.path().join("pending");
    fs::write(&path, b"pending cache bytes")?;
    let cleanup_failed = Arc::new(AtomicBool::new(false));

    let pending = PendingCacheFile::new(path.clone(), Arc::clone(&cleanup_failed));
    drop(pending);

    assert!(!path.exists());
    assert!(!cleanup_failed.load(Ordering::Acquire));
    Ok(())
}

async fn stale_reader_contract() -> TestResult {
    let parent = tempfile::tempdir()?;
    let reader = ObjectReader::new(parent.path(), 1_024, 4_096)?;
    let object = GitObject::new(GitObjectKind::Blob, b"race".to_vec())?;
    let key = specification(FIRST_REPOSITORY, &object)?.cache_key();
    let old_path = parent.path().join("old-cache-entry");
    let repaired_path = parent.path().join("repaired-cache-entry");
    fs::write(&old_path, b"old")?;
    fs::write(&repaired_path, b"repaired")?;
    let stale = DiskEntry {
        path: old_path,
        length: 3,
    };
    reader.disk.insert(key.clone(), stale.clone()).await;
    reader
        .disk
        .insert(
            key.clone(),
            DiskEntry {
                path: repaired_path.clone(),
                length: 8,
            },
        )
        .await;

    reader.remove_disk_entry_if_current(&key, &stale).await;

    let current = reader
        .disk
        .get(&key)
        .await
        .ok_or("repair entry was removed")?;
    assert_eq!(current.path, repaired_path);
    Ok(())
}

async fn cache_recovery_contract() -> TestResult {
    let parent = tempfile::tempdir()?;
    let object = GitObject::new(GitObjectKind::Blob, b"cache recovery".to_vec())?;
    let first_specification = specification(FIRST_REPOSITORY, &object)?;
    let reads = Arc::new(AtomicUsize::new(0));
    let reader = ObjectReader::new(parent.path(), 1_024, 4_096)?;

    assert_eq!(
        read(&reader, &first_specification, &object, &reads)
            .await?
            .as_ref(),
        object.data()
    );
    assert_eq!(
        read(&reader, &first_specification, &object, &reads)
            .await?
            .as_ref(),
        object.data()
    );
    assert_eq!(reads.load(Ordering::SeqCst), 1);

    reader.clear_memory();
    assert_eq!(
        read(&reader, &first_specification, &object, &reads)
            .await?
            .as_ref(),
        object.data()
    );
    assert_eq!(reads.load(Ordering::SeqCst), 1);

    reader.clear_memory();
    let cache_file = only_cache_file(parent.path())?;
    tokio::fs::write(cache_file, vec![b'x'; 1024 * 1024]).await?;
    assert_eq!(
        read(&reader, &first_specification, &object, &reads)
            .await?
            .as_ref(),
        object.data()
    );
    assert_eq!(reads.load(Ordering::SeqCst), 2);

    let other_repository = specification(SECOND_REPOSITORY, &object)?;
    assert_eq!(
        read(&reader, &other_repository, &object, &reads)
            .await?
            .as_ref(),
        object.data()
    );
    assert_eq!(reads.load(Ordering::SeqCst), 3);

    drop(reader);
    let stale_file = parent.path().join(CACHE_DIRECTORY_NAME).join("stale");
    fs::write(&stale_file, b"crash leftover")?;
    assert!(stale_file.exists());
    let replacement = ObjectReader::new(parent.path(), 1_024, 4_096)?;
    assert_eq!(cache_file_count(parent.path())?, 0);
    assert_eq!(
        read(&replacement, &first_specification, &object, &reads)
            .await?
            .as_ref(),
        object.data()
    );
    assert_eq!(reads.load(Ordering::SeqCst), 4);
    Ok(())
}

async fn empty_object_read_contract() -> TestResult {
    let parent = tempfile::tempdir()?;
    let object = GitObject::new(GitObjectKind::Blob, Vec::new())?;
    let object_specification = specification(FIRST_REPOSITORY, &object)?;
    let fetches = AtomicUsize::new(0);
    let reader = ObjectReader::new(parent.path(), 1_024, 4_096)?;

    let bytes = reader
        .read_from_authority(&object_specification, |_range| {
            fetches.fetch_add(1, Ordering::SeqCst);
            async { Ok(Vec::new()) }
        })
        .await?;

    assert!(bytes.is_empty());
    assert_eq!(fetches.load(Ordering::SeqCst), 1);
    assert!(only_cache_file(parent.path()).is_ok());
    Ok(())
}

async fn authority_range_contract() -> TestResult {
    let parent = tempfile::tempdir()?;
    let object = GitObject::new(GitObjectKind::Blob, b"bounded range".to_vec())?;
    let object_specification = specification(FIRST_REPOSITORY, &object)?;
    let fetches = AtomicUsize::new(0);
    let observed_start = AtomicU64::new(0);
    let observed_end = AtomicU64::new(0);
    let reader = ObjectReader::new(parent.path(), 1_024, 4_096)?;

    for _ in 0..2 {
        let bytes = reader
            .read_from_authority(&object_specification, |range| {
                fetches.fetch_add(1, Ordering::SeqCst);
                observed_start.store(range.start, Ordering::SeqCst);
                observed_end.store(range.end, Ordering::SeqCst);
                let bytes = object.data().to_vec();
                async move { Ok(bytes) }
            })
            .await?;
        assert_eq!(bytes.as_ref(), object.data());
    }

    assert_eq!(fetches.load(Ordering::SeqCst), 1);
    assert_eq!(observed_start.load(Ordering::SeqCst), 128);
    assert_eq!(
        observed_end.load(Ordering::SeqCst),
        128 + u64::try_from(object.data().len())?
    );
    Ok(())
}

async fn cleanup_failure_contract() -> TestResult {
    let parent = tempfile::tempdir()?;
    let reader = ObjectReader::new(parent.path(), 1_024, 4_096)?;
    let object = GitObject::new(GitObjectKind::Blob, b"not admitted".to_vec())?;
    let object_specification = specification(FIRST_REPOSITORY, &object)?;
    let undeletable = reader.cache_directory.join("undeletable");
    fs::create_dir(&undeletable)?;
    let failing_key = CacheKey {
        repository_id: SECOND_REPOSITORY,
        object_id: *object.id(),
    };

    reader
        .disk
        .insert(
            failing_key.clone(),
            DiskEntry {
                path: undeletable,
                length: 0,
            },
        )
        .await;
    reader.disk.invalidate(&failing_key).await;
    reader.disk.run_pending_tasks().await;
    assert!(reader.disk_cleanup_failed.load(Ordering::Acquire));

    reader
        .insert_disk(object_specification.cache_key(), Arc::from(object.data()))
        .await;
    assert_eq!(cache_file_count(parent.path())?, 0);
    Ok(())
}

async fn invalid_authority_contract() -> TestResult {
    let parent = tempfile::tempdir()?;
    let object = GitObject::new(GitObjectKind::Blob, b"valid".to_vec())?;
    let specification = specification(FIRST_REPOSITORY, &object)?;
    let reader = ObjectReader::new(parent.path(), 1_024, 4_096)?;
    let result = reader
        .read_with(&specification, || async { Ok(b"invalid".to_vec()) })
        .await;
    assert!(matches!(result, Err(ObjectReadError::InvalidPayload(_))));
    assert!(fs::read_dir(parent.path())?.next().is_some());
    assert!(only_cache_file(parent.path()).is_err());
    Ok(())
}

async fn capacity_contract() -> TestResult {
    let parent = tempfile::tempdir()?;
    let object = GitObject::new(GitObjectKind::Blob, b"larger than tiers".to_vec())?;
    let specification = specification(FIRST_REPOSITORY, &object)?;
    let reads = Arc::new(AtomicUsize::new(0));
    let reader = ObjectReader::new(parent.path(), 4, 4)?;

    read(&reader, &specification, &object, &reads).await?;
    read(&reader, &specification, &object, &reads).await?;
    assert_eq!(reads.load(Ordering::SeqCst), 2);
    assert_eq!(reader.memory.weighted_size(), 0);
    assert_eq!(reader.disk.weighted_size(), 0);
    assert!(only_cache_file(parent.path()).is_err());
    Ok(())
}

async fn empty_object_capacity_contract() -> TestResult {
    let parent = tempfile::tempdir()?;
    let object = GitObject::new(GitObjectKind::Blob, Vec::new())?;
    let reads = Arc::new(AtomicUsize::new(0));
    let reader = ObjectReader::new(parent.path(), 128, 128)?;

    for suffix in 1..=3 {
        let repository_id = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0700 + suffix);
        let object_specification = specification(repository_id, &object)?;
        read(&reader, &object_specification, &object, &reads).await?;
    }
    reader.memory.run_pending_tasks();
    reader.disk.run_pending_tasks().await;

    assert_eq!(reads.load(Ordering::SeqCst), 3);
    assert_eq!(reader.memory.weighted_size(), 128);
    assert_eq!(reader.disk.weighted_size(), 128);
    assert_eq!(cache_file_count(parent.path())?, 2);
    Ok(())
}

fn specification(repository_id: Uuid, object: &GitObject) -> TestResult<ObjectReadSpecification> {
    Ok(ObjectReadSpecification {
        repository_id,
        object_id: *object.id(),
        kind: object.kind(),
        byte_offset: 128,
        byte_length: u64::try_from(object.data().len())?,
    })
}

async fn read(
    reader: &ObjectReader,
    specification: &ObjectReadSpecification,
    object: &GitObject,
    reads: &Arc<AtomicUsize>,
) -> Result<Arc<[u8]>, ObjectReadError> {
    reader
        .read_with(specification, || {
            reads.fetch_add(1, Ordering::SeqCst);
            let bytes = object.data().to_vec();
            async move { Ok(bytes) }
        })
        .await
}

fn only_cache_file(parent: &Path) -> TestResult<std::path::PathBuf> {
    let instance = parent.join(CACHE_DIRECTORY_NAME);
    let mut files = fs::read_dir(instance)?
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name() != CACHE_MARKER_NAME);
    let file = files.next().ok_or("cache file is missing")?.path();
    if files.next().is_some() {
        return Err("cache contained more than one file".into());
    }
    Ok(file)
}

fn cache_file_count(parent: &Path) -> TestResult<usize> {
    let instance = parent.join(CACHE_DIRECTORY_NAME);
    let mut count = 0;
    for entry in fs::read_dir(instance)? {
        let entry = entry?;
        if entry.file_name() != CACHE_MARKER_NAME && entry.file_type()?.is_file() {
            count += 1;
        }
    }
    Ok(count)
}
