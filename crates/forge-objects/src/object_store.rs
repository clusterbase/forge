use std::{error::Error, fmt, ops::Range};

use futures_util::StreamExt;
use object_store::{
    Attribute, Attributes, GetOptions, GetResult, ObjectStore, ObjectStoreExt, PutMode, PutOptions,
    aws::AmazonS3Builder, gcp::GoogleCloudStorageBuilder, path::Path,
};
use sha2::{Digest, Sha256};

const CHECKSUM_ATTRIBUTE: &str = "forge-sha256";

/// Maximum number of bytes returned by one range request.
pub const MAX_RANGE_BYTES: u64 = 8 * 1024 * 1024;

/// SHA-256 checksum computed and verified by Forge.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ObjectChecksum([u8; 32]);

impl ObjectChecksum {
    /// Returns the checksum bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// Explicit selection of one authoritative object-store backend.
#[derive(Clone)]
pub enum ObjectStoreConfig {
    /// S3-compatible storage with explicit credentials and path-style requests.
    S3 {
        /// Object-store HTTPS origin (HTTP is allowed for local staging).
        endpoint: String,
        /// Bucket name.
        bucket: String,
        /// Signing region.
        region: String,
        /// Access key identifier.
        access_key: String,
        /// Secret signing key.
        secret_key: String,
    },
    /// Native GCS using application default credentials or workload identity.
    Gcs {
        /// Bucket name.
        bucket: String,
    },
}

impl ObjectStoreConfig {
    /// Configures an S3-compatible bucket.
    pub fn s3(
        endpoint: impl Into<String>,
        bucket: impl Into<String>,
        region: impl Into<String>,
        access_key: impl Into<String>,
        secret_key: impl Into<String>,
    ) -> Self {
        Self::S3 {
            endpoint: endpoint.into(),
            bucket: bucket.into(),
            region: region.into(),
            access_key: access_key.into(),
            secret_key: secret_key.into(),
        }
    }

    /// Configures a native GCS bucket without a persistent cloud key.
    pub fn gcs(bucket: impl Into<String>) -> Self {
        Self::Gcs {
            bucket: bucket.into(),
        }
    }
}

/// Immutable storage with provider-independent checksums and bounded reads.
pub struct ImmutableObjectStore {
    inner: Box<dyn ObjectStore>,
}

impl ImmutableObjectStore {
    /// Builds the selected provider using the existing object-store library.
    ///
    /// # Errors
    /// Returns [`ObjectStoreError::Request`] for invalid provider configuration.
    pub fn new(config: ObjectStoreConfig) -> Result<Self, ObjectStoreError> {
        let inner: Box<dyn ObjectStore> = match config {
            ObjectStoreConfig::S3 {
                endpoint,
                bucket,
                region,
                access_key,
                secret_key,
            } => {
                let allow_http = endpoint.starts_with("http://");
                Box::new(
                    AmazonS3Builder::new()
                        .with_endpoint(endpoint)
                        .with_bucket_name(bucket)
                        .with_region(region)
                        .with_access_key_id(access_key)
                        .with_secret_access_key(secret_key)
                        .with_allow_http(allow_http)
                        .with_virtual_hosted_style_request(false)
                        .build()
                        .map_err(map_store_error)?,
                )
            }
            ObjectStoreConfig::Gcs { bucket } => Box::new(
                GoogleCloudStorageBuilder::new()
                    .with_bucket_name(bucket)
                    .build()
                    .map_err(map_store_error)?,
            ),
        };
        Ok(Self { inner })
    }

    /// Creates an immutable value and its application-level SHA-256 checksum.
    ///
    /// # Errors
    ///
    /// Returns [`ObjectStoreError::AlreadyExists`] when the key already exists,
    /// or a request error when the conditional write fails.
    pub async fn create(
        &self,
        key: &str,
        bytes: Vec<u8>,
    ) -> Result<ObjectChecksum, ObjectStoreError> {
        let path = parse_path(key)?;
        let checksum = checksum(&bytes);
        let mut attributes = Attributes::new();
        attributes.insert(
            Attribute::Metadata(CHECKSUM_ATTRIBUTE.into()),
            checksum_hex(&checksum).into(),
        );
        let options = PutOptions {
            mode: PutMode::Create,
            attributes,
            ..PutOptions::default()
        };
        self.inner
            .put_opts(&path, bytes.into(), options)
            .await
            .map_err(map_store_error)?;
        Ok(checksum)
    }

    /// Reads at most `max_bytes` and verifies the stored application checksum.
    ///
    /// # Errors
    ///
    /// Returns an error for missing values or checksums, oversized values,
    /// checksum mismatches, invalid keys, and failed storage requests.
    pub async fn read(&self, key: &str, max_bytes: usize) -> Result<Vec<u8>, ObjectStoreError> {
        let path = parse_path(key)?;
        let result = self.inner.get(&path).await.map_err(map_store_error)?;
        let maximum = u64::try_from(max_bytes).unwrap_or(u64::MAX);
        if result.meta.size > maximum {
            return Err(ObjectStoreError::ObjectTooLarge {
                actual: result.meta.size,
                maximum,
            });
        }
        let expected = result
            .attributes
            .get(&Attribute::Metadata(CHECKSUM_ATTRIBUTE.into()))
            .map(|value| value.as_ref().to_owned())
            .ok_or(ObjectStoreError::MissingChecksum)?;
        let bytes = collect_bounded(result, maximum).await?;
        let actual = checksum(&bytes);
        if checksum_hex(&actual) != expected {
            return Err(ObjectStoreError::ChecksumMismatch);
        }
        Ok(bytes)
    }

    /// Reads one bounded half-open byte range.
    ///
    /// # Errors
    ///
    /// Returns [`ObjectStoreError::InvalidRange`] for reversed, oversized, or
    /// out-of-bounds ranges, or when storage returns a different range length.
    pub async fn read_range(
        &self,
        key: &str,
        range: Range<u64>,
    ) -> Result<Vec<u8>, ObjectStoreError> {
        let length = range
            .end
            .checked_sub(range.start)
            .filter(|length| *length <= MAX_RANGE_BYTES)
            .ok_or(ObjectStoreError::InvalidRange)?;
        let path = parse_path(key)?;
        if length == 0 {
            let metadata = self.inner.head(&path).await.map_err(map_store_error)?;
            if range.start <= metadata.size {
                return Ok(Vec::new());
            }
            return Err(ObjectStoreError::InvalidRange);
        }
        let result = self
            .inner
            .get_opts(&path, GetOptions::new().with_range(Some(range)))
            .await
            .map_err(map_store_error)?;
        let bytes = collect_bounded(result, length).await.map_err(|error| {
            if matches!(error, ObjectStoreError::ObjectTooLarge { .. }) {
                ObjectStoreError::InvalidRange
            } else {
                error
            }
        })?;
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) != length {
            return Err(ObjectStoreError::InvalidRange);
        }
        Ok(bytes)
    }

    #[cfg(test)]
    const fn garbage_collector(&self) -> GarbageCollector<'_> {
        GarbageCollector { store: self }
    }
}

#[cfg(test)]
struct GarbageCollector<'a> {
    store: &'a ImmutableObjectStore,
}

#[cfg(test)]
impl GarbageCollector<'_> {
    async fn delete(&self, key: &str) -> Result<(), ObjectStoreError> {
        let path = parse_path(key)?;
        self.store
            .inner
            .delete(&path)
            .await
            .map_err(map_store_error)
    }
}

/// Failure from the immutable object-store contract.
#[derive(Debug)]
pub enum ObjectStoreError {
    /// Conditional creation found an existing key.
    AlreadyExists,
    /// The requested key does not exist.
    NotFound,
    /// The value has no Forge checksum metadata.
    MissingChecksum,
    /// The downloaded bytes do not match their Forge checksum.
    ChecksumMismatch,
    /// A full read exceeded its caller-provided bound.
    ObjectTooLarge {
        /// Actual or reported byte length.
        actual: u64,
        /// Maximum permitted byte length.
        maximum: u64,
    },
    /// A range was empty, too large, or incompletely returned.
    InvalidRange,
    /// The S3-compatible provider or client rejected a request.
    Request(object_store::Error),
}

impl fmt::Display for ObjectStoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyExists => formatter.write_str("immutable object already exists"),
            Self::NotFound => formatter.write_str("object not found"),
            Self::MissingChecksum => formatter.write_str("object has no Forge checksum"),
            Self::ChecksumMismatch => formatter.write_str("object checksum mismatch"),
            Self::ObjectTooLarge { actual, maximum } => {
                write!(formatter, "object length {actual} exceeds limit {maximum}")
            }
            Self::InvalidRange => formatter.write_str("invalid or incomplete object range"),
            Self::Request(error) => error.fmt(formatter),
        }
    }
}

impl Error for ObjectStoreError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Request(error) => Some(error),
            _ => None,
        }
    }
}

fn parse_path(key: &str) -> Result<Path, ObjectStoreError> {
    Path::parse(key)
        .map_err(object_store::Error::from)
        .map_err(map_store_error)
}

fn map_store_error(error: object_store::Error) -> ObjectStoreError {
    match error {
        object_store::Error::AlreadyExists { .. } => ObjectStoreError::AlreadyExists,
        object_store::Error::NotFound { .. } => ObjectStoreError::NotFound,
        other => ObjectStoreError::Request(other),
    }
}

fn checksum(bytes: &[u8]) -> ObjectChecksum {
    ObjectChecksum(Sha256::digest(bytes).into())
}

async fn collect_bounded(result: GetResult, maximum: u64) -> Result<Vec<u8>, ObjectStoreError> {
    let mut bytes = Vec::new();
    let mut stream = result.into_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(map_store_error)?;
        let actual = u64::try_from(bytes.len())
            .unwrap_or(u64::MAX)
            .saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
        if actual > maximum {
            return Err(ObjectStoreError::ObjectTooLarge { actual, maximum });
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn checksum_hex(checksum: &ObjectChecksum) -> String {
    checksum
        .0
        .iter()
        .fold(String::with_capacity(64), |mut encoded, byte| {
            use fmt::Write as _;
            let _write_result = write!(encoded, "{byte:02x}");
            encoded
        })
}

#[cfg(test)]
mod tests {
    use std::{env, io, process::Command, time::SystemTime};

    use super::*;
    use crate::{
        GitObject, GitObjectKind, SEGMENT_HEADER_LENGTH, SegmentHeader, SegmentIndex,
        encode_segment,
    };

    type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

    const IMMUTABLE_KEY: &str = "contract/immutable";
    const CORRUPT_KEY: &str = "contract/corrupt";
    const SEGMENT_KEY: &str = "contract/segment";

    #[test]
    #[ignore = "requires c3 credentials and LAN access"]
    fn c3_proves_the_s3_compatibility_contract() -> TestResult {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        runtime.block_on(c3_contract_with_cleanup())
    }

    #[test]
    #[ignore = "requires a dedicated staging GCS bucket and application default credentials"]
    fn gcs_proves_the_immutable_storage_contract() -> TestResult {
        let bucket = required_env("FORGE_GCS_TEST_BUCKET")?;
        require(
            bucket.ends_with("-staging"),
            "GCS contract requires a staging bucket",
        )?;
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let store = ImmutableObjectStore::new(ObjectStoreConfig::gcs(bucket))?;
                let store = ImmutableObjectStore {
                    inner: Box::new(object_store::prefix::PrefixStore::new(
                        store.inner,
                        test_bucket_name()?,
                    )),
                };
                let outcome = prove_contract(&store).await;
                if outcome.is_err() {
                    cleanup_gcs_contract(&store).await?;
                }
                outcome
            })
    }

    async fn cleanup_gcs_contract(store: &ImmutableObjectStore) -> TestResult {
        for key in [IMMUTABLE_KEY, CORRUPT_KEY, SEGMENT_KEY] {
            match store.garbage_collector().delete(key).await {
                Ok(()) | Err(ObjectStoreError::NotFound) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    async fn c3_contract_with_cleanup() -> TestResult {
        let endpoint = required_env("C3_ENDPOINT")?;
        let access_key = required_env("AWS_ACCESS_KEY_ID")?;
        let secret_key = required_env("AWS_SECRET_ACCESS_KEY")?;
        let mut bucket = TestBucket::create(test_bucket_name()?)?;

        let store = ImmutableObjectStore::new(ObjectStoreConfig::s3(
            endpoint,
            bucket.name(),
            "us-east-1",
            access_key,
            secret_key,
        ))?;
        let contract = prove_contract(&store).await;
        let cleanup = bucket.cleanup();
        match (contract, cleanup) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(primary), Ok(())) => Err(primary),
            (Ok(()), Err(cleanup)) => Err(cleanup.into()),
            (Err(primary), Err(cleanup)) => Err(io::Error::other(format!(
                "{primary}; c3 test-bucket cleanup also failed: {cleanup}"
            ))
            .into()),
        }
    }

    async fn prove_contract(store: &ImmutableObjectStore) -> TestResult {
        let body = b"forge-object-store-contract".to_vec();
        let (first, second) = tokio::join!(
            store.create(IMMUTABLE_KEY, body.clone()),
            store.create(IMMUTABLE_KEY, body.clone()),
        );
        let created_checksum = match (first, second) {
            (Ok(checksum), Err(ObjectStoreError::AlreadyExists))
            | (Err(ObjectStoreError::AlreadyExists), Ok(checksum)) => checksum,
            results => {
                return Err(io::Error::other(format!(
                    "concurrent create must have one winner: {results:?}"
                ))
                .into());
            }
        };
        require(
            created_checksum == super::checksum(&body),
            "create returned wrong checksum",
        )?;
        let overwrite = store.create(IMMUTABLE_KEY, b"replacement".to_vec()).await;
        require(
            matches!(overwrite, Err(ObjectStoreError::AlreadyExists)),
            "conditional creation allowed an overwrite",
        )?;
        require(
            store.read(IMMUTABLE_KEY, 1024).await? == body,
            "immediate read did not return the durable bytes",
        )?;
        let maximum = body.len() - 1;
        require(
            matches!(
                store.read(IMMUTABLE_KEY, maximum).await,
                Err(ObjectStoreError::ObjectTooLarge {
                    actual,
                    maximum: returned_maximum,
                }) if actual == u64::try_from(body.len())?
                    && returned_maximum == u64::try_from(maximum)?
            ),
            "oversized full read did not report its exact bound",
        )?;
        require(
            store.read_range(IMMUTABLE_KEY, 6..18).await? == b"object-store",
            "range read returned the wrong bytes",
        )?;
        require(
            matches!(
                store
                    .read_range(IMMUTABLE_KEY, 0..(MAX_RANGE_BYTES + 1))
                    .await,
                Err(ObjectStoreError::InvalidRange)
            ),
            "oversized range was accepted",
        )?;

        put_corrupt_value(store).await?;
        require(
            matches!(
                store.read(CORRUPT_KEY, 1024).await,
                Err(ObjectStoreError::ChecksumMismatch)
            ),
            "application checksum mismatch was accepted",
        )?;
        prove_segment_range_contract(store).await?;

        let garbage_collector = store.garbage_collector();
        garbage_collector.delete(IMMUTABLE_KEY).await?;
        garbage_collector.delete(CORRUPT_KEY).await?;
        garbage_collector.delete(SEGMENT_KEY).await?;
        require(
            matches!(
                store.read(IMMUTABLE_KEY, 1024).await,
                Err(ObjectStoreError::NotFound)
            ),
            "garbage-collector deletion left the object readable",
        )?;
        Ok(())
    }

    async fn prove_segment_range_contract(store: &ImmutableObjectStore) -> TestResult {
        let graph = real_git_graph()?;
        let commit = graph
            .iter()
            .find(|object| object.kind() == GitObjectKind::Commit)
            .ok_or_else(|| io::Error::other("fixture has no commit"))?;
        let commit_id = *commit.id();
        let expected = commit.data().to_vec();
        let empty = GitObject::new(GitObjectKind::Blob, Vec::new())?;
        let empty_id = *empty.id();
        let mut graph = graph;
        graph.push(empty);
        let segment = encode_segment(&graph)?.into_bytes();
        store.create(SEGMENT_KEY, segment).await?;

        let header_bytes = store
            .read_range(SEGMENT_KEY, 0..SEGMENT_HEADER_LENGTH as u64)
            .await?;
        let header = SegmentHeader::decode(&header_bytes)?;
        let index_bytes = store.read_range(SEGMENT_KEY, header.index_range()).await?;
        let index = SegmentIndex::decode(&header, &index_bytes)?;
        let location = index
            .locate(&commit_id)
            .ok_or_else(|| io::Error::other("commit was not indexed"))?;
        let payload = store.read_range(SEGMENT_KEY, location.range()).await?;

        location.validate_payload(&payload)?;
        require(
            payload == expected,
            "c3 range read returned the wrong commit",
        )?;

        let empty_location = index
            .locate(&empty_id)
            .ok_or_else(|| io::Error::other("empty blob was not indexed"))?;
        let empty_payload = store
            .read_range(SEGMENT_KEY, empty_location.range())
            .await?;
        empty_location.validate_payload(&empty_payload)?;
        require(
            empty_payload.is_empty(),
            "c3 empty range returned unexpected bytes",
        )
        .map_err(Into::into)
    }

    fn real_git_graph() -> TestResult<Vec<GitObject>> {
        let blob = GitObject::new(GitObjectKind::Blob, b"hello forge\n".to_vec())?;
        let mut tree_bytes = b"100644 README.md\0".to_vec();
        tree_bytes.extend_from_slice(blob.id().as_bytes());
        let tree = GitObject::new(GitObjectKind::Tree, tree_bytes)?;
        let commit_bytes = format!(
            "tree {}\nauthor Forge <forge@example.com> 0 +0000\ncommitter Forge <forge@example.com> 0 +0000\n\ninitial\n",
            tree.id()
        )
        .into_bytes();
        let commit = GitObject::new(GitObjectKind::Commit, commit_bytes)?;
        Ok(vec![blob, tree, commit])
    }

    async fn put_corrupt_value(store: &ImmutableObjectStore) -> TestResult {
        let mut attributes = Attributes::new();
        attributes.insert(
            Attribute::Metadata(CHECKSUM_ATTRIBUTE.into()),
            "0000000000000000000000000000000000000000000000000000000000000000".into(),
        );
        store
            .inner
            .put_opts(
                &Path::from(CORRUPT_KEY),
                b"corrupt".to_vec().into(),
                PutOptions {
                    attributes,
                    ..PutOptions::default()
                },
            )
            .await?;
        Ok(())
    }

    fn required_env(name: &str) -> TestResult<String> {
        env::var(name).map_err(|_| {
            io::Error::other(format!(
                "{name} is required for the ignored c3 contract test"
            ))
            .into()
        })
    }

    fn test_bucket_name() -> TestResult<String> {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_nanos();
        Ok(format!("forge-contract-{}-{nanos}", std::process::id()))
    }

    struct TestBucket {
        name: String,
        cleaned: bool,
    }

    impl TestBucket {
        fn create(name: String) -> io::Result<Self> {
            let mut bucket = Self {
                name,
                cleaned: false,
            };
            if let Err(primary) = run_rclone(["mkdir", &format!("c3:{}", bucket.name)]) {
                return match bucket.cleanup() {
                    Ok(()) => Err(primary),
                    Err(cleanup) => Err(io::Error::other(format!(
                        "{primary}; c3 test-bucket cleanup also failed: {cleanup}"
                    ))),
                };
            }
            Ok(bucket)
        }

        fn name(&self) -> &str {
            &self.name
        }

        fn cleanup(&mut self) -> io::Result<()> {
            run_rclone(["purge", &format!("c3:{}", self.name)])?;
            self.cleaned = true;
            Ok(())
        }
    }

    impl Drop for TestBucket {
        fn drop(&mut self) {
            if !self.cleaned {
                let _cleanup = self.cleanup();
            }
        }
    }

    fn run_rclone<const N: usize>(args: [&str; N]) -> io::Result<()> {
        let output = Command::new("rclone").args(args).output()?;
        if output.status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "rclone failed with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )))
        }
    }

    fn require(condition: bool, message: &str) -> io::Result<()> {
        if condition {
            Ok(())
        } else {
            Err(io::Error::other(message))
        }
    }
}
