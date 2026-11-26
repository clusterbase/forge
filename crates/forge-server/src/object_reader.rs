use std::{
    error::Error as StdError,
    fmt,
    fs::{File, OpenOptions},
    future::Future,
    io::{self, Write as _},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use forge_core::{GitObjectId, GitObjectKind};
use forge_objects::{
    GitObject, ImmutableObjectStore, ObjectStoreError, SegmentError, validate_object_payload,
};
use forge_postgres::{ObjectLookupError, PublishedObjectLocation, find_published_object};
use moka::{
    future::{Cache as AsyncCache, FutureExt as _},
    ops::compute,
    sync::Cache,
};
use tempfile::{NamedTempFile, TempDir};
use tokio::io::AsyncReadExt as _;
use uuid::Uuid;

use crate::storage::ImmutableStore;

const CACHE_ENTRY_OVERHEAD_BYTES: usize = 64;
const CACHE_DIRECTORY_NAME: &str = "forge-object-cache";
const CACHE_LOCK_NAME: &str = ".forge-object-cache.lock";
const CACHE_MARKER_NAME: &str = ".forge-object-cache-owned";
const CACHE_MARKER_CONTENT: &[u8] = b"forge-object-cache-v1\n";
const CACHE_STAGING_PREFIX: &str = ".forge-object-cache-init-";

/// Disposable repository-scoped RAM and `NVMe` object-body caches.
pub struct ObjectReader {
    memory: Cache<CacheKey, Arc<[u8]>>,
    disk: AsyncCache<CacheKey, DiskEntry>,
    memory_capacity: u64,
    disk_capacity: u64,
    next_file: AtomicU64,
    disk_cleanup_failed: Arc<AtomicBool>,
    cache_directory: PathBuf,
    _cache_lock: File,
}

struct PendingCacheFile {
    path: Option<PathBuf>,
    cleanup_failed: Arc<AtomicBool>,
}

impl PendingCacheFile {
    const fn new(path: PathBuf, cleanup_failed: Arc<AtomicBool>) -> Self {
        Self {
            path: Some(path),
            cleanup_failed,
        }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for PendingCacheFile {
    fn drop(&mut self) {
        let Some(path) = self.path.take() else {
            return;
        };
        if let Err(error) = std::fs::remove_file(path)
            && error.kind() != io::ErrorKind::NotFound
        {
            self.cleanup_failed.store(true, Ordering::Release);
        }
    }
}

impl ObjectReader {
    /// Creates one Forge-owned `NVMe` cache beneath `cache_parent`.
    ///
    /// Any prior contents are discarded so crash leftovers cannot escape this
    /// process's capacity accounting. The parent must therefore be dedicated
    /// to one Forge server instance.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the cache directory cannot be created.
    pub fn new(
        cache_parent: &Path,
        ram_capacity_bytes: u64,
        nvme_capacity_bytes: u64,
    ) -> io::Result<Self> {
        let cache_lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(cache_parent.join(CACHE_LOCK_NAME))?;
        cache_lock.try_lock()?;
        let cache_directory = cache_parent.join(CACHE_DIRECTORY_NAME);
        let replace_existing = validate_existing_cache_directory(&cache_directory)?;
        let staged_directory = tempfile::Builder::new()
            .prefix(CACHE_STAGING_PREFIX)
            .tempdir_in(cache_parent)?;
        std::fs::write(
            staged_directory.path().join(CACHE_MARKER_NAME),
            CACHE_MARKER_CONTENT,
        )?;
        if replace_existing {
            std::fs::remove_dir_all(&cache_directory)?;
        }
        std::fs::rename(staged_directory.path(), &cache_directory)?;
        let memory = Cache::builder()
            .max_capacity(ram_capacity_bytes)
            .weigher(|_key: &CacheKey, value: &Arc<[u8]>| object_weight(value.len()))
            .build();
        let disk_cleanup_failed = Arc::new(AtomicBool::new(false));
        let listener_cleanup_failed = Arc::clone(&disk_cleanup_failed);
        let disk = AsyncCache::builder()
            .max_capacity(nvme_capacity_bytes)
            .weigher(|_key: &CacheKey, entry: &DiskEntry| object_weight(entry.length))
            .async_eviction_listener(move |_key, entry, _cause| {
                let cleanup_failed = Arc::clone(&listener_cleanup_failed);
                async move {
                    if let Err(error) = tokio::fs::remove_file(entry.path).await
                        && error.kind() != io::ErrorKind::NotFound
                    {
                        cleanup_failed.store(true, Ordering::Release);
                    }
                }
                .boxed()
            })
            .build();
        Ok(Self {
            memory,
            disk,
            memory_capacity: ram_capacity_bytes,
            disk_capacity: nvme_capacity_bytes,
            next_file: AtomicU64::new(0),
            disk_cleanup_failed,
            cache_directory,
            _cache_lock: cache_lock,
        })
    }

    /// Discards every object body held in RAM.
    pub fn clear_memory(&self) {
        self.memory.invalidate_all();
        self.memory.run_pending_tasks();
    }

    pub(crate) fn temporary_directory(&self) -> io::Result<TempDir> {
        tempfile::tempdir_in(&self.cache_directory)
    }

    /// Resolves, reads, and validates one published repository object.
    ///
    /// Callers must establish authorization and reachability before invoking
    /// this method. Missing catalog rows intentionally reveal no upload state.
    ///
    /// # Errors
    ///
    /// Returns an error for missing published objects, rejected catalog or
    /// object-store reads, and bytes that fail Git object validation.
    pub async fn read_published(
        &self,
        client: &tokio_postgres::Client,
        authority: &ImmutableObjectStore,
        repository_id: Uuid,
        object_id: GitObjectId,
    ) -> Result<Arc<[u8]>, ObjectReadError> {
        self.read_published_from(client, authority, repository_id, object_id)
            .await
    }

    pub(crate) async fn read_published_from<S: ImmutableStore>(
        &self,
        client: &tokio_postgres::Client,
        authority: &S,
        repository_id: Uuid,
        object_id: GitObjectId,
    ) -> Result<Arc<[u8]>, ObjectReadError> {
        self.read_published_parts_from(client, authority, repository_id, object_id)
            .await
            .map(|(_, bytes)| bytes)
    }

    #[cfg(test)]
    pub(crate) async fn read_git_object_from<S: ImmutableStore>(
        &self,
        client: &tokio_postgres::Client,
        authority: &S,
        repository_id: Uuid,
        object_id: GitObjectId,
    ) -> Result<GitObject, ObjectReadError> {
        let (kind, bytes) = self
            .read_published_parts_from(client, authority, repository_id, object_id)
            .await?;
        GitObject::new(kind, bytes.to_vec()).map_err(ObjectReadError::InvalidPayload)
    }

    pub(crate) async fn read_authoritative_git_object_from<S: ImmutableStore>(
        &self,
        client: &tokio_postgres::Client,
        authority: &S,
        repository_id: Uuid,
        object_id: GitObjectId,
    ) -> Result<GitObject, ObjectReadError> {
        self.read_authoritative_git_object(client, authority, repository_id, object_id, false)
            .await
    }

    pub(crate) async fn refresh_git_object_from<S: ImmutableStore>(
        &self,
        client: &tokio_postgres::Client,
        authority: &S,
        repository_id: Uuid,
        object_id: GitObjectId,
    ) -> Result<GitObject, ObjectReadError> {
        self.read_authoritative_git_object(client, authority, repository_id, object_id, true)
            .await
    }

    async fn read_authoritative_git_object<S: ImmutableStore>(
        &self,
        client: &tokio_postgres::Client,
        authority: &S,
        repository_id: Uuid,
        object_id: GitObjectId,
        refresh_cache: bool,
    ) -> Result<GitObject, ObjectReadError> {
        let location = find_published_object(client, repository_id, object_id)
            .await?
            .ok_or(ObjectReadError::NotFound)?;
        let specification = ObjectReadSpecification::new(repository_id, object_id, &location)?;
        let range = specification.range()?;
        let bytes = authority
            .read_range(location.object_key(), range)
            .await
            .map_err(ObjectReadError::Authority)?;
        specification
            .validate(&bytes)
            .map_err(ObjectReadError::InvalidPayload)?;
        if refresh_cache {
            let key = specification.cache_key();
            self.memory.invalidate(&key);
            self.remove_disk_entry(&key).await;
            let bytes = Arc::<[u8]>::from(bytes);
            self.insert_disk(key.clone(), Arc::clone(&bytes)).await;
            self.insert_memory(key, Arc::clone(&bytes));
            return GitObject::new(location.kind(), bytes.to_vec())
                .map_err(ObjectReadError::InvalidPayload);
        }
        GitObject::new(location.kind(), bytes).map_err(ObjectReadError::InvalidPayload)
    }

    pub(crate) async fn read_published_parts_from<S: ImmutableStore>(
        &self,
        client: &tokio_postgres::Client,
        authority: &S,
        repository_id: Uuid,
        object_id: GitObjectId,
    ) -> Result<(GitObjectKind, Arc<[u8]>), ObjectReadError> {
        let location = find_published_object(client, repository_id, object_id)
            .await?
            .ok_or(ObjectReadError::NotFound)?;
        self.read_located_parts_from(authority, repository_id, object_id, &location)
            .await
    }

    // The caller must resolve this location through the repository's published
    // catalog, even when the body is cached. This method does no authorization.
    pub(crate) async fn read_located_parts_from<S: ImmutableStore>(
        &self,
        authority: &S,
        repository_id: Uuid,
        object_id: GitObjectId,
        location: &PublishedObjectLocation,
    ) -> Result<(GitObjectKind, Arc<[u8]>), ObjectReadError> {
        let specification = ObjectReadSpecification::new(repository_id, object_id, location)?;
        let kind = location.kind();
        let object_key = location.object_key().to_owned();
        let bytes = self
            .read_from_authority(&specification, |range| {
                authority.read_range(&object_key, range)
            })
            .await?;
        Ok((kind, bytes))
    }

    async fn read_from_authority<F, Fut>(
        &self,
        specification: &ObjectReadSpecification,
        fetch: F,
    ) -> Result<Arc<[u8]>, ObjectReadError>
    where
        F: FnOnce(std::ops::Range<u64>) -> Fut,
        Fut: Future<Output = Result<Vec<u8>, ObjectStoreError>>,
    {
        let range = specification.range()?;
        self.read_with(specification, || fetch(range)).await
    }

    async fn read_with<F, Fut>(
        &self,
        specification: &ObjectReadSpecification,
        fetch: F,
    ) -> Result<Arc<[u8]>, ObjectReadError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Vec<u8>, ObjectStoreError>>,
    {
        let key = specification.cache_key();
        if let Some(bytes) = self.memory.get(&key) {
            if specification.validate(&bytes).is_ok() {
                return Ok(bytes);
            }
            self.memory.invalidate(&key);
        }
        if let Some(entry) = self.disk.get(&key).await {
            if let Ok(bytes) = read_bounded_file(&entry.path, specification.byte_length).await
                && specification.validate(&bytes).is_ok()
            {
                let bytes = Arc::<[u8]>::from(bytes);
                self.insert_memory(key, Arc::clone(&bytes));
                return Ok(bytes);
            }
            self.remove_disk_entry_if_current(&key, &entry).await;
        }

        let bytes = fetch().await.map_err(ObjectReadError::Authority)?;
        specification
            .validate(&bytes)
            .map_err(ObjectReadError::InvalidPayload)?;
        let bytes = Arc::<[u8]>::from(bytes);
        self.insert_disk(key.clone(), Arc::clone(&bytes)).await;
        self.insert_memory(key, Arc::clone(&bytes));
        Ok(bytes)
    }

    fn insert_memory(&self, key: CacheKey, bytes: Arc<[u8]>) {
        if u64::from(object_weight(bytes.len())) <= self.memory_capacity {
            self.memory.insert(key, bytes);
            self.memory.run_pending_tasks();
        }
    }

    async fn insert_disk(&self, key: CacheKey, bytes: Arc<[u8]>) {
        if u64::from(object_weight(bytes.len())) > self.disk_capacity
            || self.disk_cleanup_failed.load(Ordering::Acquire)
        {
            return;
        }
        let sequence = self.next_file.fetch_add(1, Ordering::Relaxed);
        let file_name = format!("{}-{}-{sequence}", key.repository_id, key.object_id);
        let path = self.cache_directory.join(file_name);
        let cache_directory = self.cache_directory.clone();
        let length = bytes.len();
        let temporary = tokio::task::spawn_blocking(move || -> io::Result<NamedTempFile> {
            let mut file = NamedTempFile::new_in(cache_directory)?;
            file.write_all(&bytes)?;
            Ok(file)
        })
        .await;
        let Ok(Ok(temporary)) = temporary else {
            return;
        };
        if temporary.persist(&path).is_err() {
            return;
        }
        let mut pending =
            PendingCacheFile::new(path.clone(), Arc::clone(&self.disk_cleanup_failed));
        self.disk.insert(key, DiskEntry { path, length }).await;
        pending.disarm();
        self.disk.run_pending_tasks().await;
    }

    async fn remove_disk_entry(&self, key: &CacheKey) {
        self.disk.invalidate(key).await;
        self.disk.run_pending_tasks().await;
    }

    async fn remove_disk_entry_if_current(&self, key: &CacheKey, expected: &DiskEntry) {
        let expected_path = expected.path.clone();
        self.disk
            .entry_by_ref(key)
            .and_compute_with(move |current| async move {
                if current.is_some_and(|entry| entry.value().path == expected_path) {
                    compute::Op::Remove
                } else {
                    compute::Op::Nop
                }
            })
            .await;
        self.disk.run_pending_tasks().await;
    }
}

fn validate_existing_cache_directory(cache_directory: &Path) -> io::Result<bool> {
    if !cache_directory.exists() {
        return Ok(false);
    }
    match std::fs::read(cache_directory.join(CACHE_MARKER_NAME)) {
        Ok(marker) if marker == CACHE_MARKER_CONTENT => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if std::fs::read_dir(cache_directory)?.next().is_none() {
                Ok(true)
            } else {
                Err(unowned_cache_directory())
            }
        }
        Ok(_) => Err(unowned_cache_directory()),
        Err(error) => Err(error),
    }
}

fn unowned_cache_directory() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "refusing to clear an unowned object-cache directory",
    )
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct CacheKey {
    repository_id: Uuid,
    object_id: GitObjectId,
}

#[derive(Clone, Debug)]
struct DiskEntry {
    path: PathBuf,
    length: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ObjectReadSpecification {
    repository_id: Uuid,
    object_id: GitObjectId,
    kind: GitObjectKind,
    byte_offset: u64,
    byte_length: u64,
}

impl ObjectReadSpecification {
    fn new(
        repository_id: Uuid,
        object_id: GitObjectId,
        location: &PublishedObjectLocation,
    ) -> Result<Self, ObjectReadError> {
        let specification = Self {
            repository_id,
            object_id,
            kind: location.kind(),
            byte_offset: location.byte_offset(),
            byte_length: location.byte_length(),
        };
        specification.range()?;
        Ok(specification)
    }

    const fn cache_key(&self) -> CacheKey {
        CacheKey {
            repository_id: self.repository_id,
            object_id: self.object_id,
        }
    }

    fn range(&self) -> Result<std::ops::Range<u64>, ObjectReadError> {
        self.byte_offset
            .checked_add(self.byte_length)
            .map(|end| self.byte_offset..end)
            .ok_or(ObjectReadError::InvalidCatalog)
    }

    fn validate(&self, bytes: &[u8]) -> Result<(), SegmentError> {
        validate_object_payload(self.object_id, self.kind, self.byte_length, bytes)
    }
}

/// Failure to read and validate one published Git object.
#[derive(Debug)]
pub enum ObjectReadError {
    /// No durably published catalog row exists for the repository object.
    NotFound,
    /// The authoritative `PostgreSQL` catalog lookup failed.
    Catalog(ObjectLookupError),
    /// Catalog metadata could not form one bounded object-store range.
    InvalidCatalog,
    /// The authoritative object store rejected the bounded range read.
    Authority(ObjectStoreError),
    /// Bytes from the authority or a cache failed Git object validation.
    InvalidPayload(SegmentError),
}

impl fmt::Display for ObjectReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => formatter.write_str("published object not found"),
            Self::Catalog(error) => error.fmt(formatter),
            Self::InvalidCatalog => formatter.write_str("invalid published-object location"),
            Self::Authority(error) => error.fmt(formatter),
            Self::InvalidPayload(error) => error.fmt(formatter),
        }
    }
}

impl StdError for ObjectReadError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Catalog(error) => Some(error),
            Self::Authority(error) => Some(error),
            Self::InvalidPayload(error) => Some(error),
            Self::NotFound | Self::InvalidCatalog => None,
        }
    }
}

impl From<ObjectLookupError> for ObjectReadError {
    fn from(error: ObjectLookupError) -> Self {
        Self::Catalog(error)
    }
}

fn object_weight(length: usize) -> u32 {
    u32::try_from(length.saturating_add(CACHE_ENTRY_OVERHEAD_BYTES)).unwrap_or(u32::MAX)
}

async fn read_bounded_file(path: &Path, expected_length: u64) -> io::Result<Vec<u8>> {
    let file = tokio::fs::File::open(path).await?;
    if file.metadata().await?.len() != expected_length {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "cached object length does not match its catalog entry",
        ));
    }
    let capacity = usize::try_from(expected_length)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "cached object is too large"))?;
    let mut bytes = Vec::with_capacity(capacity);
    file.take(expected_length.saturating_add(1))
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() != capacity {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "cached object changed while it was read",
        ));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests;
