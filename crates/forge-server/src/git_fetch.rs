use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::PathBuf,
};

use axum::{body::Body, body::Bytes};
use forge_core::{
    GitObjectId, GitObjectKind, MAX_EXTERNAL_GRAPH_REFERENCES, MAX_IMPORT_BYTES,
    MAX_IMPORT_OBJECTS, MAX_SEGMENT_BYTES, MAX_SEGMENT_OBJECTS,
};
use forge_git::{OwnedPackObject, UploadPackError, encode_large_response};
use forge_objects::{GitObject, ObjectStoreError, SegmentError, validate_segment};
use forge_postgres::{ObjectLookupError, PublishedObjectLocation, find_published_objects};
use thiserror::Error;
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _, AsyncWriteExt as _};
use tokio_postgres::Client;
use uuid::Uuid;

use crate::{GitAdmission, ObjectReadError, ObjectReader, storage::ImmutableStore};

const MAX_LARGE_RESPONSE_DURATION: std::time::Duration = std::time::Duration::from_mins(10);
const MAX_OPEN_SEGMENT_FILES: usize = 32;

pub(super) fn large_response_body(
    file: tokio::fs::File,
    admission: std::sync::Arc<GitAdmission>,
) -> Body {
    large_response_body_with_duration(file, admission, MAX_LARGE_RESPONSE_DURATION)
}

fn large_response_body_with_duration(
    file: tokio::fs::File,
    admission: std::sync::Arc<GitAdmission>,
    maximum_duration: std::time::Duration,
) -> Body {
    let (sender, receiver) = tokio::sync::mpsc::channel::<Result<Bytes, io::Error>>(1);
    tokio::spawn(async move {
        let transfer = async move {
            let mut file = file;
            let _admission = admission;
            loop {
                let mut bytes = vec![0_u8; 64 * 1024];
                let read = file.read(&mut bytes).await?;
                if read == 0 {
                    return Ok::<_, io::Error>(());
                }
                bytes.truncate(read);
                if sender.send(Ok(Bytes::from(bytes))).await.is_err() {
                    return Ok(());
                }
            }
        };
        let _ = tokio::time::timeout(maximum_duration, transfer).await;
    });
    let stream = futures_util::stream::unfold(receiver, |mut receiver| async move {
        receiver.recv().await.map(|result| (result, receiver))
    });
    Body::from_stream(stream)
}

#[derive(Clone, Copy)]
pub(super) enum GraphReadMode {
    #[cfg(test)]
    Cached,
    Authority,
    AuthorityAndRefresh,
}

pub(super) async fn load_graph<S: ImmutableStore>(
    client: &Client,
    authority: &S,
    reader: &ObjectReader,
    repository_id: Uuid,
    roots: &[GitObjectId],
    mode: GraphReadMode,
) -> Result<Vec<GitObject>, FetchGraphError> {
    let mut scheduled = HashSet::new();
    let mut pending = VecDeque::new();
    for root in roots {
        if scheduled.insert(*root) {
            pending.push_back((*root, None));
        }
    }
    let mut expected_kinds = HashMap::new();
    let mut objects: BTreeMap<GitObjectId, GitObject> = BTreeMap::new();
    let mut total_bytes = 0_u64;

    while let Some((object_id, expected_kind)) = pending.pop_front() {
        let expected_kind = expected_kind.or_else(|| expected_kinds.get(&object_id).copied());
        if let Some(object) = objects.get(&object_id) {
            validate_kind(object_id, expected_kind, object.kind())?;
            continue;
        }
        if objects.len() >= MAX_SEGMENT_OBJECTS {
            return Err(FetchGraphError::TooManyObjects {
                maximum: MAX_SEGMENT_OBJECTS,
            });
        }
        let object = match mode {
            #[cfg(test)]
            GraphReadMode::Cached => {
                reader
                    .read_git_object_from(client, authority, repository_id, object_id)
                    .await?
            }
            GraphReadMode::Authority => {
                reader
                    .read_authoritative_git_object_from(client, authority, repository_id, object_id)
                    .await?
            }
            GraphReadMode::AuthorityAndRefresh => {
                reader
                    .refresh_git_object_from(client, authority, repository_id, object_id)
                    .await?
            }
        };
        validate_kind(object_id, expected_kind, object.kind())?;
        total_bytes = total_bytes
            .checked_add(u64::try_from(object.data().len()).unwrap_or(u64::MAX))
            .ok_or(FetchGraphError::GraphTooLarge {
                maximum: MAX_SEGMENT_BYTES,
            })?;
        if total_bytes > MAX_SEGMENT_BYTES {
            return Err(FetchGraphError::GraphTooLarge {
                maximum: MAX_SEGMENT_BYTES,
            });
        }
        for reference in object.references() {
            let referenced_id = reference.id();
            let referenced_kind = reference.kind();
            if let Some(prior) = expected_kinds.insert(referenced_id, referenced_kind)
                && prior != referenced_kind
            {
                return Err(FetchGraphError::KindMismatch {
                    object_id: referenced_id,
                    expected: prior,
                    actual: referenced_kind,
                });
            }
            if let Some(loaded) = objects.get(&referenced_id) {
                validate_kind(referenced_id, Some(referenced_kind), loaded.kind())?;
            } else if scheduled.insert(referenced_id) {
                if scheduled.len() > MAX_SEGMENT_OBJECTS {
                    return Err(FetchGraphError::TooManyObjects {
                        maximum: MAX_SEGMENT_OBJECTS,
                    });
                }
                pending.push_back((referenced_id, Some(referenced_kind)));
            }
        }
        objects.insert(object_id, object);
    }

    Ok(objects.into_values().collect())
}

#[derive(Clone)]
struct LocalObject {
    id: GitObjectId,
    kind: GitObjectKind,
    path: PathBuf,
    offset: u64,
    length: u64,
}

struct StagedBody {
    bytes: Vec<u8>,
    path: PathBuf,
    offset: u64,
}

struct SegmentCache {
    directory: PathBuf,
    paths: HashMap<String, PathBuf>,
    files: HashMap<String, tokio::fs::File>,
    file_order: VecDeque<String>,
    cached_bytes: u64,
    next_segment: usize,
    ranges_path: PathBuf,
    ranges: tokio::fs::File,
    ranges_length: u64,
}

pub(super) async fn build_large_response<S: ImmutableStore>(
    admission: &std::sync::Arc<GitAdmission>,
    client: &Client,
    authority: &S,
    reader: &ObjectReader,
    repository_id: Uuid,
    roots: Vec<GitObjectId>,
) -> Result<tokio::fs::File, LargeFetchError> {
    let directory = reader.temporary_directory()?;
    let objects =
        stage_reachable_objects(client, authority, repository_id, &roots, directory.path()).await?;
    let generated = admission
        .spawn(move || generate_large_response(&directory, objects))
        .await
        .map_err(|_| LargeFetchError::WorkerStopped)??;
    Ok(tokio::fs::File::from_std(generated))
}

fn generate_large_response(
    directory: &tempfile::TempDir,
    objects: BTreeMap<GitObjectId, LocalObject>,
) -> Result<File, LargeFetchError> {
    let object_count = objects.len();
    let mut objects = objects.into_values().collect::<Vec<_>>();
    objects.sort_by(|left, right| {
        left.path
            .cmp(&right.path)
            .then(left.offset.cmp(&right.offset))
            .then(left.id.cmp(&right.id))
    });
    let mut file = None;
    let mut output = tempfile::NamedTempFile::new_in(directory.path())?;
    let encoded = objects.into_iter().map(|location| {
        read_local_object(&mut file, &location)
            .map(|body| OwnedPackObject::new(location.id, location.kind, body))
            .map_err(|error| UploadPackError::Git(error.to_string()))
    });
    encode_large_response(output.as_file_mut(), object_count, encoded)?;
    output.as_file_mut().seek(SeekFrom::Start(0))?;
    Ok(output.into_file())
}

async fn stage_reachable_objects<S: ImmutableStore>(
    client: &Client,
    authority: &S,
    repository_id: Uuid,
    roots: &[GitObjectId],
    directory: &std::path::Path,
) -> Result<BTreeMap<GitObjectId, LocalObject>, LargeFetchError> {
    let mut scheduled = HashSet::new();
    let mut pending = VecDeque::new();
    for root in roots {
        if scheduled.insert(*root) {
            pending.push_back(*root);
        }
    }
    let mut expected_kinds = HashMap::new();
    let mut objects = BTreeMap::new();
    let mut total_bytes = 0_u64;
    let mut cache = SegmentCache::new(directory).await?;
    while !pending.is_empty() {
        if scheduled.len() > MAX_IMPORT_OBJECTS {
            return Err(LargeFetchError::RepositoryTooLarge);
        }
        let batch = take_lookup_batch(&mut pending);
        let mut locations = find_published_objects(client, repository_id, &batch)
            .await?
            .into_iter()
            .collect::<HashMap<_, _>>();
        if locations.len() != batch.len() {
            return Err(LargeFetchError::InvalidGraph);
        }
        for id in batch {
            let location = locations.remove(&id).ok_or(LargeFetchError::InvalidGraph)?;
            validate_expected_kind(&expected_kinds, id, location.kind())?;
            let staged = cache.stage(authority, &location).await?;
            total_bytes = total_bytes
                .checked_add(u64::try_from(staged.bytes.len()).unwrap_or(u64::MAX))
                .ok_or(LargeFetchError::RepositoryTooLarge)?;
            if total_bytes > MAX_IMPORT_BYTES {
                return Err(LargeFetchError::RepositoryTooLarge);
            }
            let object = GitObject::new(location.kind(), staged.bytes)?;
            if object.id() != &id {
                return Err(LargeFetchError::InvalidGraph);
            }
            if objects
                .insert(
                    id,
                    LocalObject {
                        id,
                        kind: location.kind(),
                        path: staged.path,
                        offset: staged.offset,
                        length: location.byte_length(),
                    },
                )
                .is_some()
            {
                return Err(LargeFetchError::InvalidCatalog);
            }
            schedule_references(
                &object,
                &objects,
                &mut expected_kinds,
                &mut scheduled,
                &mut pending,
            )?;
        }
    }
    cache.finish().await?;
    Ok(objects)
}

fn take_lookup_batch(pending: &mut VecDeque<GitObjectId>) -> Vec<GitObjectId> {
    let count = pending.len().min(MAX_EXTERNAL_GRAPH_REFERENCES);
    pending.drain(..count).collect()
}

fn validate_expected_kind(
    expected: &HashMap<GitObjectId, GitObjectKind>,
    id: GitObjectId,
    actual: GitObjectKind,
) -> Result<(), LargeFetchError> {
    if expected.get(&id).is_some_and(|kind| *kind != actual) {
        return Err(LargeFetchError::InvalidGraph);
    }
    Ok(())
}

fn schedule_references(
    object: &GitObject,
    objects: &BTreeMap<GitObjectId, LocalObject>,
    expected: &mut HashMap<GitObjectId, GitObjectKind>,
    scheduled: &mut HashSet<GitObjectId>,
    pending: &mut VecDeque<GitObjectId>,
) -> Result<(), LargeFetchError> {
    for reference in object.references() {
        if objects
            .get(&reference.id())
            .is_some_and(|object| object.kind != reference.kind())
        {
            return Err(LargeFetchError::InvalidGraph);
        }
        if expected
            .insert(reference.id(), reference.kind())
            .is_some_and(|prior| prior != reference.kind())
        {
            return Err(LargeFetchError::InvalidGraph);
        }
        if scheduled.insert(reference.id()) {
            pending.push_back(reference.id());
        }
    }
    Ok(())
}

impl SegmentCache {
    async fn new(directory: &std::path::Path) -> Result<Self, std::io::Error> {
        let ranges_path = directory.join("selected-object-ranges");
        let ranges = tokio::fs::File::create(&ranges_path).await?;
        Ok(Self {
            directory: directory.to_owned(),
            paths: HashMap::new(),
            files: HashMap::new(),
            file_order: VecDeque::new(),
            cached_bytes: 0,
            next_segment: 0,
            ranges_path,
            ranges,
            ranges_length: 0,
        })
    }

    async fn stage<S: ImmutableStore>(
        &mut self,
        authority: &S,
        location: &PublishedObjectLocation,
    ) -> Result<StagedBody, LargeFetchError> {
        validate_location(location)?;
        if let Some(path) = self.paths.get(location.object_key()).cloned() {
            let bytes = self.read_cached(location).await?;
            return Ok(StagedBody {
                bytes,
                path,
                offset: location.byte_offset(),
            });
        }
        if location.segment_length() <= MAX_IMPORT_BYTES.saturating_sub(self.cached_bytes) {
            return self.cache_segment(authority, location).await;
        }
        self.stage_range(authority, location).await
    }

    async fn cache_segment<S: ImmutableStore>(
        &mut self,
        authority: &S,
        location: &PublishedObjectLocation,
    ) -> Result<StagedBody, LargeFetchError> {
        let maximum = usize::try_from(location.segment_length())
            .map_err(|_| LargeFetchError::InvalidCatalog)?;
        let bytes = authority.read(location.object_key(), maximum).await?;
        if bytes.len() != maximum {
            return Err(LargeFetchError::InvalidCatalog);
        }
        validate_segment(&bytes)?;
        let body = location_body(&bytes, location)?.to_vec();
        let path = self
            .directory
            .join(format!("segment-{}", self.next_segment));
        self.next_segment = self.next_segment.saturating_add(1);
        tokio::fs::write(&path, bytes).await?;
        self.cached_bytes = self
            .cached_bytes
            .checked_add(location.segment_length())
            .ok_or(LargeFetchError::RepositoryTooLarge)?;
        self.paths
            .insert(location.object_key().to_owned(), path.clone());
        self.open_file(location.object_key(), &path).await?;
        Ok(StagedBody {
            bytes: body,
            path,
            offset: location.byte_offset(),
        })
    }

    async fn read_cached(
        &mut self,
        location: &PublishedObjectLocation,
    ) -> Result<Vec<u8>, LargeFetchError> {
        let path = self
            .paths
            .get(location.object_key())
            .cloned()
            .ok_or(LargeFetchError::InvalidCatalog)?;
        self.open_file(location.object_key(), &path).await?;
        let file = self
            .files
            .get_mut(location.object_key())
            .ok_or(LargeFetchError::InvalidCatalog)?;
        file.seek(SeekFrom::Start(location.byte_offset())).await?;
        let length =
            usize::try_from(location.byte_length()).map_err(|_| LargeFetchError::InvalidCatalog)?;
        let mut bytes = vec![0; length];
        file.read_exact(&mut bytes).await?;
        Ok(bytes)
    }

    async fn open_file(&mut self, key: &str, path: &std::path::Path) -> Result<(), std::io::Error> {
        if self.files.contains_key(key) {
            return Ok(());
        }
        if self.files.len() == MAX_OPEN_SEGMENT_FILES
            && let Some(evicted) = self.file_order.pop_front()
        {
            self.files.remove(&evicted);
        }
        self.files
            .insert(key.to_owned(), tokio::fs::File::open(path).await?);
        self.file_order.push_back(key.to_owned());
        Ok(())
    }

    async fn stage_range<S: ImmutableStore>(
        &mut self,
        authority: &S,
        location: &PublishedObjectLocation,
    ) -> Result<StagedBody, LargeFetchError> {
        let end = location
            .byte_offset()
            .checked_add(location.byte_length())
            .ok_or(LargeFetchError::InvalidCatalog)?;
        let bytes = authority
            .read_range(location.object_key(), location.byte_offset()..end)
            .await?;
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) != location.byte_length() {
            return Err(LargeFetchError::InvalidCatalog);
        }
        let offset = self.ranges_length;
        self.ranges.write_all(&bytes).await?;
        self.ranges_length = self
            .ranges_length
            .checked_add(location.byte_length())
            .ok_or(LargeFetchError::RepositoryTooLarge)?;
        Ok(StagedBody {
            bytes,
            path: self.ranges_path.clone(),
            offset,
        })
    }

    async fn finish(mut self) -> Result<(), std::io::Error> {
        self.ranges.flush().await
    }
}

fn validate_location(location: &PublishedObjectLocation) -> Result<(), LargeFetchError> {
    let end = location
        .byte_offset()
        .checked_add(location.byte_length())
        .ok_or(LargeFetchError::InvalidCatalog)?;
    if location.segment_length() > MAX_SEGMENT_BYTES || end > location.segment_length() {
        return Err(LargeFetchError::InvalidCatalog);
    }
    Ok(())
}

fn location_body<'a>(
    segment: &'a [u8],
    location: &PublishedObjectLocation,
) -> Result<&'a [u8], LargeFetchError> {
    let start =
        usize::try_from(location.byte_offset()).map_err(|_| LargeFetchError::InvalidCatalog)?;
    let length =
        usize::try_from(location.byte_length()).map_err(|_| LargeFetchError::InvalidCatalog)?;
    let end = start
        .checked_add(length)
        .ok_or(LargeFetchError::InvalidCatalog)?;
    segment
        .get(start..end)
        .ok_or(LargeFetchError::InvalidCatalog)
}

fn read_local_object(
    current: &mut Option<(PathBuf, File)>,
    object: &LocalObject,
) -> Result<Vec<u8>, LargeFetchError> {
    if current
        .as_ref()
        .is_none_or(|(path, _)| path != &object.path)
    {
        *current = Some((object.path.clone(), File::open(&object.path)?));
    }
    let (_, file) = current.as_mut().ok_or(LargeFetchError::InvalidCatalog)?;
    file.seek(SeekFrom::Start(object.offset))?;
    let length = usize::try_from(object.length).map_err(|_| LargeFetchError::InvalidCatalog)?;
    let mut body = vec![0; length];
    file.read_exact(&mut body)?;
    Ok(body)
}

#[derive(Debug, Error)]
pub(super) enum LargeFetchError {
    #[error(transparent)]
    Catalog(#[from] ObjectLookupError),
    #[error(transparent)]
    Store(#[from] ObjectStoreError),
    #[error(transparent)]
    Segment(#[from] SegmentError),
    #[error(transparent)]
    Pack(#[from] UploadPackError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("published repository catalog is invalid")]
    InvalidCatalog,
    #[error("published repository graph is invalid")]
    InvalidGraph,
    #[error("published repository exceeds the large fetch bounds")]
    RepositoryTooLarge,
    #[error("large fetch worker stopped")]
    WorkerStopped,
}

fn validate_kind(
    object_id: GitObjectId,
    expected: Option<GitObjectKind>,
    actual: GitObjectKind,
) -> Result<(), FetchGraphError> {
    if let Some(expected) = expected
        && expected != actual
    {
        return Err(FetchGraphError::KindMismatch {
            object_id,
            expected,
            actual,
        });
    }
    Ok(())
}

#[derive(Debug, Error)]
pub(super) enum FetchGraphError {
    #[error("published object read failed: {0}")]
    Read(#[from] ObjectReadError),
    #[error("fetch graph contains more than {maximum} objects")]
    TooManyObjects { maximum: usize },
    #[error("fetch graph exceeds {maximum} object bytes")]
    GraphTooLarge { maximum: u64 },
    #[error("fetch graph expected {object_id} to be {expected:?}, but found {actual:?}")]
    KindMismatch {
        object_id: GitObjectId,
        expected: GitObjectKind,
        actual: GitObjectKind,
    },
}

#[cfg(test)]
mod tests {
    use std::{error::Error, sync::Arc};

    use tokio::sync::Semaphore;

    use crate::GitAdmission;

    use super::{large_response_body, large_response_body_with_duration};

    #[test]
    fn large_response_holds_admission_until_the_body_is_dropped() -> Result<(), Box<dyn Error>> {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let slots = Arc::new(Semaphore::new(1));
                let file = tempfile::tempfile()?;
                let body = large_response_body(
                    tokio::fs::File::from_std(file),
                    GitAdmission::try_acquire(Arc::clone(&slots))?,
                );

                assert_eq!(slots.available_permits(), 0);
                drop(body);
                tokio::time::timeout(std::time::Duration::from_secs(1), async {
                    while slots.available_permits() == 0 {
                        tokio::task::yield_now().await;
                    }
                })
                .await?;
                assert_eq!(slots.available_permits(), 1);
                Ok(())
            })
    }

    #[test]
    fn large_response_releases_admission_at_its_deadline() -> Result<(), Box<dyn Error>> {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let slots = Arc::new(Semaphore::new(1));
                let mut file = tempfile::tempfile()?;
                std::io::Write::write_all(&mut file, &vec![0; 128 * 1024])?;
                std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(0))?;
                let body = large_response_body_with_duration(
                    tokio::fs::File::from_std(file),
                    GitAdmission::try_acquire(Arc::clone(&slots))?,
                    std::time::Duration::ZERO,
                );

                tokio::time::timeout(std::time::Duration::from_secs(1), async {
                    while slots.available_permits() == 0 {
                        tokio::task::yield_now().await;
                    }
                })
                .await?;
                assert_eq!(slots.available_permits(), 1);
                drop(body);
                Ok(())
            })
    }
}
