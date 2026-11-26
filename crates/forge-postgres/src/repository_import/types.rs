use std::{error::Error as StdError, fmt};

use forge_core::{GitObjectId, GitObjectKind, GitRefName};
use sha2::{Digest, Sha256};
use tokio_postgres::Error;
use uuid::Uuid;

use crate::ObjectPublication;

/// Fixed lifetime of an active resumable repository import.
pub const IMPORT_ATTEMPT_SECONDS: i64 = 7 * 24 * 60 * 60;

/// Durable state of one repository import attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImportAttemptState {
    /// Bounded segments and ref pages may be staged.
    Active,
    /// The immutable manifests are closed to further staging.
    Sealed,
    /// One generation made the complete import visible.
    Published,
    /// The attempt cannot be resumed or published.
    Failed,
}

/// Resumable durable status of one repository import attempt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImportAttemptStatus {
    pub(super) repository_id: Uuid,
    pub(super) attempt_id: Uuid,
    pub(super) state: ImportAttemptState,
    pub(super) snapshot_checksum: [u8; 32],
    pub(super) expires_at_unix_seconds: Option<i64>,
    pub(super) segments: Vec<ImportSegmentReceipt>,
    pub(super) ref_pages: Vec<ImportRefPageReceipt>,
}

impl ImportAttemptStatus {
    /// Returns the target repository.
    #[must_use]
    pub const fn repository_id(&self) -> Uuid {
        self.repository_id
    }

    /// Returns the caller-supplied idempotency identity.
    #[must_use]
    pub const fn attempt_id(&self) -> Uuid {
        self.attempt_id
    }

    /// Returns the durable lifecycle state.
    #[must_use]
    pub const fn state(&self) -> ImportAttemptState {
        self.state
    }

    /// Returns the source snapshot digest bound to the attempt.
    #[must_use]
    pub const fn snapshot_checksum(&self) -> [u8; 32] {
        self.snapshot_checksum
    }

    /// Returns the active or sealed attempt deadline.
    #[must_use]
    pub const fn expires_at_unix_seconds(&self) -> Option<i64> {
        self.expires_at_unix_seconds
    }

    /// Returns accepted segment receipts in position order.
    #[must_use]
    pub fn segments(&self) -> &[ImportSegmentReceipt] {
        &self.segments
    }

    /// Returns accepted ref-page receipts in position order.
    #[must_use]
    pub fn ref_pages(&self) -> &[ImportRefPageReceipt] {
        &self.ref_pages
    }
}

/// Metadata for one verified import segment already durable in object storage.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImportSegment {
    /// Attempt-owned immutable object-store key.
    pub object_key: String,
    /// Segment encoding version.
    pub format_version: u16,
    /// Complete encoded segment length.
    pub byte_length: u64,
    /// Application SHA-256 checksum of the segment bytes.
    pub checksum: [u8; 32],
    /// Validated objects indexed by the segment.
    pub objects: Vec<ObjectPublication>,
}

/// Durable receipt for one accepted import segment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImportSegmentReceipt {
    pub(super) position: u16,
    pub(super) checksum: [u8; 32],
    pub(super) byte_length: u64,
    pub(super) object_count: usize,
}

impl ImportSegmentReceipt {
    /// Returns the stable zero-based segment position.
    #[must_use]
    pub const fn position(&self) -> u16 {
        self.position
    }

    /// Returns the accepted segment checksum.
    #[must_use]
    pub const fn checksum(&self) -> [u8; 32] {
        self.checksum
    }

    /// Returns the complete encoded segment length.
    #[must_use]
    pub const fn byte_length(&self) -> u64 {
        self.byte_length
    }

    /// Returns the number of unique objects in the segment.
    #[must_use]
    pub const fn object_count(&self) -> usize {
        self.object_count
    }
}

/// Durable receipt for one accepted import ref page.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImportRefPageReceipt {
    pub(super) position: u16,
    pub(super) checksum: [u8; 32],
    pub(super) ref_count: usize,
}

impl ImportRefPageReceipt {
    /// Returns the stable zero-based ref-page position.
    #[must_use]
    pub const fn position(&self) -> u16 {
        self.position
    }

    /// Returns the accepted canonical page checksum.
    #[must_use]
    pub const fn checksum(&self) -> [u8; 32] {
        self.checksum
    }

    /// Returns the number of refs in the page.
    #[must_use]
    pub const fn ref_count(&self) -> usize {
        self.ref_count
    }
}

/// One branch or tag target in the final import manifest.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImportRef {
    /// Fully qualified branch or tag name.
    pub name: GitRefName,
    /// Exact object ID installed at finalization.
    pub object_id: GitObjectId,
}

/// One immutable segment in a sealed repository import manifest.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SealedImportSegment {
    /// Stable segment catalog identifier.
    pub id: Uuid,
    /// Attempt-owned immutable object-store key.
    pub object_key: String,
    /// Complete encoded segment length.
    pub byte_length: u64,
    /// Application SHA-256 checksum of the complete segment.
    pub checksum: [u8; 32],
}

/// One object catalog entry in a sealed repository import manifest.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SealedImportObject {
    /// Canonical Git object identifier.
    pub id: GitObjectId,
    /// Validated Git object kind.
    pub kind: GitObjectKind,
    /// Segment position containing the object.
    pub segment_position: u16,
    /// Absolute object-body byte offset in the segment.
    pub byte_offset: u64,
    /// Raw object-body byte length.
    pub byte_length: u64,
}

/// Closed immutable inputs that must validate before atomic publication.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SealedRepositoryImport {
    /// Target repository.
    pub repository_id: Uuid,
    /// Import attempt whose inputs are now closed.
    pub attempt_id: Uuid,
    /// Repository default branch that must exist in the final refs.
    pub default_ref: GitRefName,
    /// Segments in stable position order.
    pub segments: Vec<SealedImportSegment>,
    /// Complete staged object catalog.
    pub objects: Vec<SealedImportObject>,
    /// Complete branch and tag manifest in canonical order.
    pub refs: Vec<ImportRef>,
}

/// One actor-bound command to stage a verified import segment.
pub struct StageImportSegment<'a> {
    /// Authenticated actor that owns the import.
    pub actor_id: Uuid,
    /// Empty repository receiving the import.
    pub repository_id: Uuid,
    /// Durable import-attempt identity.
    pub attempt_id: Uuid,
    /// Stable zero-based segment position.
    pub position: u16,
    /// Verified segment metadata whose bytes are already durable.
    pub segment: &'a ImportSegment,
}

/// One actor-bound command to stage a canonical final-ref page.
pub struct StageImportRefPage<'a> {
    /// Authenticated actor that owns the import.
    pub actor_id: Uuid,
    /// Empty repository receiving the import.
    pub repository_id: Uuid,
    /// Durable import-attempt identity.
    pub attempt_id: Uuid,
    /// Stable zero-based page position.
    pub position: u16,
    /// SHA-256 checksum of the canonical page entries.
    pub checksum: [u8; 32],
    /// Strictly ordered branch and tag targets.
    pub refs: &'a [ImportRef],
}

/// Failure to start, resume, inspect, or stage a repository import.
#[derive(Debug)]
pub enum RepositoryImportError {
    /// The actor lacks current write access to the repository.
    PermissionDenied,
    /// The target repository does not exist.
    RepositoryNotFound,
    /// The target already has published source state.
    RepositoryNotEmpty,
    /// The idempotency identity is bound to another import command.
    AttemptConflict,
    /// The requested import attempt does not exist.
    AttemptNotFound,
    /// Another resumable import already owns the empty repository.
    AttemptInProgress,
    /// Stored import metadata violates Forge's invariants.
    InvalidStoredMetadata,
    /// The attempt is not active or its fixed deadline passed.
    AttemptNotActive,
    /// A stable staged position is already bound to different content.
    ItemConflict,
    /// The segment upload key was not protected before bytes were uploaded.
    UploadNotProtected,
    /// A supplied item was empty or exceeded a fixed import bound.
    LimitExceeded {
        /// Rejected field.
        field: &'static str,
        /// Supplied value.
        actual: u64,
        /// Largest accepted value.
        maximum: u64,
    },
    /// One object range overflows or extends beyond its segment.
    InvalidObjectRange,
    /// One segment repeats an object ID or an earlier segment already staged it.
    DuplicateObject,
    /// The segment encoding version is unsupported.
    UnsupportedSegmentFormat,
    /// The object-store key does not identify this attempt and position.
    InvalidObjectKey,
    /// The supplied page checksum does not bind its ref entries.
    ChecksumMismatch,
    /// A ref page is not a strict canonical branch-and-tag ordering.
    InvalidRefPage,
    /// The staged segment or ref-page positions do not match finalization's exact manifest size.
    IncompleteManifest,
    /// `PostgreSQL` rejected the operation.
    Database(Error),
}

impl fmt::Display for RepositoryImportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PermissionDenied => formatter.write_str("repository write access is required"),
            Self::RepositoryNotFound => formatter.write_str("repository does not exist"),
            Self::RepositoryNotEmpty => formatter.write_str("repository is not empty"),
            Self::AttemptConflict => {
                formatter.write_str("import attempt belongs to a different command")
            }
            Self::AttemptNotFound => formatter.write_str("import attempt does not exist"),
            Self::AttemptInProgress => {
                formatter.write_str("another repository import is already in progress")
            }
            Self::InvalidStoredMetadata => {
                formatter.write_str("stored repository import metadata is invalid")
            }
            Self::AttemptNotActive => formatter.write_str("import attempt is not active"),
            Self::ItemConflict => {
                formatter.write_str("import item position belongs to different content")
            }
            Self::UploadNotProtected => formatter.write_str("import upload is not protected"),
            Self::LimitExceeded {
                field,
                actual,
                maximum,
            } => write!(
                formatter,
                "import {field} {actual} exceeds maximum {maximum}"
            ),
            Self::InvalidObjectRange => {
                formatter.write_str("import object range exceeds its segment")
            }
            Self::DuplicateObject => formatter.write_str("import repeats an object ID"),
            Self::UnsupportedSegmentFormat => {
                formatter.write_str("import segment format is unsupported")
            }
            Self::InvalidObjectKey => formatter.write_str("invalid import segment object key"),
            Self::ChecksumMismatch => formatter.write_str("import item checksum does not match"),
            Self::InvalidRefPage => formatter.write_str("invalid import ref page"),
            Self::IncompleteManifest => {
                formatter.write_str("repository import manifest is incomplete")
            }
            Self::Database(error) => error.fmt(formatter),
        }
    }
}

impl StdError for RepositoryImportError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            Self::PermissionDenied
            | Self::RepositoryNotFound
            | Self::RepositoryNotEmpty
            | Self::AttemptConflict
            | Self::AttemptNotFound
            | Self::AttemptInProgress
            | Self::InvalidStoredMetadata
            | Self::AttemptNotActive
            | Self::ItemConflict
            | Self::UploadNotProtected
            | Self::LimitExceeded { .. }
            | Self::InvalidObjectRange
            | Self::DuplicateObject
            | Self::UnsupportedSegmentFormat
            | Self::InvalidObjectKey
            | Self::ChecksumMismatch
            | Self::InvalidRefPage
            | Self::IncompleteManifest => None,
        }
    }
}

impl From<Error> for RepositoryImportError {
    fn from(error: Error) -> Self {
        Self::Database(error)
    }
}

/// Returns the only object-store key valid for one import segment position.
#[must_use]
pub fn import_segment_object_key(repository_id: Uuid, attempt_id: Uuid, position: u16) -> String {
    format!("repositories/{repository_id}/imports/{attempt_id}/segments/{position}")
}

/// Computes the canonical SHA-256 checksum for one ordered ref page.
#[must_use]
pub fn import_ref_page_checksum(refs: &[ImportRef]) -> [u8; 32] {
    let mut digest = Sha256::new();
    for import_ref in refs {
        let name = import_ref.name.as_str().as_bytes();
        digest.update(u32::try_from(name.len()).unwrap_or(u32::MAX).to_be_bytes());
        digest.update(name);
        digest.update(import_ref.object_id.as_bytes());
    }
    digest.finalize().into()
}
