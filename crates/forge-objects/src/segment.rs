use std::ops::Range;

pub use forge_core::{
    GitObjectId, GitObjectKind, MAX_GIT_OBJECT_BYTES, MAX_SEGMENT_BYTES, MAX_SEGMENT_OBJECTS,
    SEGMENT_FORMAT_VERSION,
};
use gix_hash::Kind as HashKind;
use gix_object::{Kind as GixObjectKind, ObjectRef};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::sha1_id;

const MAGIC: &[u8; 8] = b"FORGESEG";
const HASH_SHA1: u8 = 1;
const INDEX_ENTRY_LENGTH: u64 = 40;
const SEGMENT_CHECKSUM_LENGTH: u64 = 32;

/// Number of bytes in every version-one segment header.
pub const SEGMENT_HEADER_LENGTH: usize = 64;
const _: () = assert!(MAX_GIT_OBJECT_BYTES <= super::MAX_RANGE_BYTES);

/// A syntactically valid Git object with a collision-checked identifier.
#[derive(Debug)]
pub struct GitObject {
    id: GitObjectId,
    kind: GitObjectKind,
    data: Vec<u8>,
    references: Vec<GitObjectReference>,
}

/// One repository-local object required by a validated Git object.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GitObjectReference {
    id: GitObjectId,
    kind: GitObjectKind,
}

impl GitObjectReference {
    /// Returns the referenced object identifier.
    #[must_use]
    pub const fn id(self) -> GitObjectId {
        self.id
    }

    /// Returns the kind required by the referring object.
    #[must_use]
    pub const fn kind(self) -> GitObjectKind {
        self.kind
    }
}

impl GitObject {
    /// Validates and hashes one raw Git object body.
    ///
    /// # Errors
    ///
    /// Returns an error when the body exceeds the object bound, does not parse
    /// as its declared kind, or triggers SHA-1 collision detection.
    pub fn new(kind: GitObjectKind, data: Vec<u8>) -> Result<Self, SegmentError> {
        let length = u64::try_from(data.len()).unwrap_or(u64::MAX);
        if length > MAX_GIT_OBJECT_BYTES {
            return Err(SegmentError::ObjectTooLarge {
                actual: length,
                maximum: MAX_GIT_OBJECT_BYTES,
            });
        }
        let references = git_references(kind, &data)?;
        let id = git_object_id(kind, &data)?;
        Ok(Self {
            id,
            kind,
            data,
            references,
        })
    }

    /// Returns the canonical Git object identifier.
    #[must_use]
    pub const fn id(&self) -> &GitObjectId {
        &self.id
    }

    /// Returns the object's declared and validated kind.
    #[must_use]
    pub const fn kind(&self) -> GitObjectKind {
        self.kind
    }

    /// Returns the raw Git object body.
    #[must_use]
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Returns repository-local objects required by this object.
    ///
    /// Gitlink entries are excluded because their commit IDs belong to the
    /// referenced submodule repository, not this repository.
    #[must_use]
    pub fn references(&self) -> &[GitObjectReference] {
        &self.references
    }
}

/// Encoded immutable segment ready for conditional object-store creation.
#[derive(Debug)]
pub struct EncodedSegment {
    bytes: Vec<u8>,
}

impl EncodedSegment {
    /// Returns the complete encoded segment.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Consumes the value and returns the complete encoded segment.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

/// Validated metadata from a version-one segment header.
#[derive(Clone, Debug)]
pub struct SegmentHeader {
    object_count: usize,
    index_length: u64,
    payload_length: u64,
    index_checksum: [u8; 32],
}

impl SegmentHeader {
    /// Decodes and bounds one fixed-size segment header.
    ///
    /// # Errors
    ///
    /// Returns an error for truncated, unsupported, inconsistent, empty, or
    /// oversized headers.
    pub fn decode(bytes: &[u8]) -> Result<Self, SegmentError> {
        if bytes.len() != SEGMENT_HEADER_LENGTH {
            return Err(SegmentError::TruncatedHeader);
        }
        if bytes.get(..MAGIC.len()) != Some(MAGIC) {
            return Err(SegmentError::InvalidMagic);
        }
        let version = u16::from_be_bytes(read_array(bytes, 8)?);
        if version != SEGMENT_FORMAT_VERSION {
            return Err(SegmentError::UnsupportedVersion(version));
        }
        if bytes[10] != HASH_SHA1 {
            return Err(SegmentError::UnsupportedHash(bytes[10]));
        }
        if bytes[11] != 0 {
            return Err(SegmentError::UnsupportedFlags(bytes[11]));
        }

        let object_count = usize::try_from(u32::from_be_bytes(read_array(bytes, 12)?))
            .map_err(|_| SegmentError::InvalidStructure)?;
        if object_count == 0 {
            return Err(SegmentError::EmptySegment);
        }
        if object_count > MAX_SEGMENT_OBJECTS {
            return Err(SegmentError::TooManyObjects {
                actual: object_count,
                maximum: MAX_SEGMENT_OBJECTS,
            });
        }
        let index_length = u64::from_be_bytes(read_array(bytes, 16)?);
        let expected_index_length = u64::try_from(object_count)
            .map_err(|_| SegmentError::InvalidStructure)?
            .checked_mul(INDEX_ENTRY_LENGTH)
            .ok_or(SegmentError::InvalidStructure)?;
        if index_length != expected_index_length {
            return Err(SegmentError::InvalidStructure);
        }
        let payload_length = u64::from_be_bytes(read_array(bytes, 24)?);
        let total_length = total_length(index_length, payload_length)?;
        if total_length > MAX_SEGMENT_BYTES {
            return Err(SegmentError::SegmentTooLarge {
                actual: total_length,
                maximum: MAX_SEGMENT_BYTES,
            });
        }
        let index_checksum = read_array(bytes, 32)?;
        Ok(Self {
            object_count,
            index_length,
            payload_length,
            index_checksum,
        })
    }

    /// Returns the number of indexed objects.
    #[must_use]
    pub const fn object_count(&self) -> usize {
        self.object_count
    }

    /// Returns the absolute byte range containing the index.
    #[must_use]
    pub const fn index_range(&self) -> Range<u64> {
        SEGMENT_HEADER_LENGTH as u64..SEGMENT_HEADER_LENGTH as u64 + self.index_length
    }

    /// Returns the absolute byte range containing concatenated object bodies.
    #[must_use]
    pub const fn payload_range(&self) -> Range<u64> {
        let start = SEGMENT_HEADER_LENGTH as u64 + self.index_length;
        start..start + self.payload_length
    }

    /// Returns the exact complete encoded segment length.
    #[must_use]
    pub const fn segment_length(&self) -> u64 {
        SEGMENT_HEADER_LENGTH as u64
            + self.index_length
            + self.payload_length
            + SEGMENT_CHECKSUM_LENGTH
    }
}

/// One validated index entry locating a raw Git object body.
#[derive(Clone, Debug)]
pub struct ObjectLocation {
    id: GitObjectId,
    kind: GitObjectKind,
    range: Range<u64>,
}

impl ObjectLocation {
    /// Returns the located object identifier.
    #[must_use]
    pub const fn id(&self) -> &GitObjectId {
        &self.id
    }

    /// Returns the located object kind.
    #[must_use]
    pub const fn kind(&self) -> GitObjectKind {
        self.kind
    }

    /// Returns the absolute half-open byte range within the segment.
    #[must_use]
    pub fn range(&self) -> Range<u64> {
        self.range.clone()
    }

    /// Returns the raw object body length.
    #[must_use]
    pub const fn len(&self) -> u64 {
        self.range.end - self.range.start
    }

    /// Returns whether the raw object body is empty.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Validates bytes returned by the location's bounded range read.
    ///
    /// # Errors
    ///
    /// Returns an error when the length, Git syntax, or object identifier does
    /// not match this location.
    pub fn validate_payload(&self, bytes: &[u8]) -> Result<(), SegmentError> {
        validate_object_payload(self.id, self.kind, self.len(), bytes)
    }
}

/// Validates one bounded raw Git object body against catalog metadata.
///
/// # Errors
///
/// Returns an error when the expected or actual length exceeds the object
/// bound, the lengths differ, the body is invalid for its declared kind, or
/// its collision-checked object ID differs.
pub fn validate_object_payload(
    id: GitObjectId,
    kind: GitObjectKind,
    expected_length: u64,
    bytes: &[u8],
) -> Result<(), SegmentError> {
    if expected_length > MAX_GIT_OBJECT_BYTES {
        return Err(SegmentError::ObjectTooLarge {
            actual: expected_length,
            maximum: MAX_GIT_OBJECT_BYTES,
        });
    }
    let actual_length = u64::try_from(bytes.len()).map_err(|_| SegmentError::InvalidStructure)?;
    if actual_length != expected_length {
        return Err(SegmentError::PayloadMismatch);
    }
    validate_git_body(kind, bytes)?;
    if git_object_id(kind, bytes)? != id {
        return Err(SegmentError::PayloadMismatch);
    }
    Ok(())
}

/// Independently checksum-validated, object-ID-sorted segment index.
#[derive(Debug)]
pub struct SegmentIndex {
    locations: Vec<ObjectLocation>,
}

impl SegmentIndex {
    /// Decodes an index previously fetched with [`SegmentHeader::index_range`].
    ///
    /// # Errors
    ///
    /// Returns an error when its length, checksum, order, kinds, or payload
    /// ranges do not match the validated header.
    pub fn decode(header: &SegmentHeader, bytes: &[u8]) -> Result<Self, SegmentError> {
        if u64::try_from(bytes.len()).map_err(|_| SegmentError::InvalidStructure)?
            != header.index_length
        {
            return Err(SegmentError::InvalidStructure);
        }
        if sha256(bytes) != header.index_checksum {
            return Err(SegmentError::IndexChecksumMismatch);
        }

        let payload_range = header.payload_range();
        let mut expected_offset = payload_range.start;
        let mut locations = Vec::with_capacity(header.object_count);
        for entry in bytes.chunks_exact(
            usize::try_from(INDEX_ENTRY_LENGTH).map_err(|_| SegmentError::InvalidStructure)?,
        ) {
            let id = GitObjectId::from_sha1(read_array(entry, 0)?);
            let kind = decode_object_kind(entry[20])?;
            if entry[21..24] != [0; 3] {
                return Err(SegmentError::InvalidStructure);
            }
            let offset = u64::from_be_bytes(read_array(entry, 24)?);
            let length = u64::from_be_bytes(read_array(entry, 32)?);
            if length > MAX_GIT_OBJECT_BYTES || offset != expected_offset {
                return Err(SegmentError::InvalidStructure);
            }
            let end = offset
                .checked_add(length)
                .filter(|end| *end <= payload_range.end)
                .ok_or(SegmentError::InvalidStructure)?;
            locations.push(ObjectLocation {
                id,
                kind,
                range: offset..end,
            });
            expected_offset = end;
        }
        if expected_offset != payload_range.end
            || locations.windows(2).any(|pair| pair[0].id >= pair[1].id)
        {
            return Err(SegmentError::InvalidStructure);
        }
        Ok(Self { locations })
    }

    /// Finds an object by ID using the sorted fixed-width index.
    #[must_use]
    pub fn locate(&self, id: &GitObjectId) -> Option<&ObjectLocation> {
        self.locations
            .binary_search_by_key(id, |location| location.id)
            .ok()
            .map(|position| &self.locations[position])
    }

    /// Returns every validated object location in object-ID order.
    #[must_use]
    pub fn locations(&self) -> &[ObjectLocation] {
        &self.locations
    }
}

/// Encodes validated Git objects into one deterministic immutable segment.
///
/// Objects and index entries are sorted by object ID. The fixed-width index
/// stores absolute payload ranges, and SHA-256 checksums cover both the index
/// and the complete segment.
///
/// # Errors
///
/// Returns an error for an empty input, duplicate IDs, too many objects, or an
/// encoded segment exceeding [`MAX_SEGMENT_BYTES`].
pub fn encode_segment(objects: &[GitObject]) -> Result<EncodedSegment, SegmentError> {
    if objects.is_empty() {
        return Err(SegmentError::EmptySegment);
    }
    if objects.len() > MAX_SEGMENT_OBJECTS {
        return Err(SegmentError::TooManyObjects {
            actual: objects.len(),
            maximum: MAX_SEGMENT_OBJECTS,
        });
    }

    let mut sorted: Vec<_> = objects.iter().collect();
    sorted.sort_unstable_by_key(|object| object.id);
    if sorted.windows(2).any(|pair| pair[0].id == pair[1].id) {
        return Err(SegmentError::DuplicateObject);
    }
    let object_count = u32::try_from(sorted.len()).map_err(|_| SegmentError::InvalidStructure)?;
    let index_length = u64::from(object_count)
        .checked_mul(INDEX_ENTRY_LENGTH)
        .ok_or(SegmentError::InvalidStructure)?;
    let payload_length = sorted.iter().try_fold(0_u64, |length, object| {
        length
            .checked_add(
                u64::try_from(object.data.len()).map_err(|_| SegmentError::InvalidStructure)?,
            )
            .ok_or(SegmentError::InvalidStructure)
    })?;
    let encoded_length = total_length(index_length, payload_length)?;
    if encoded_length > MAX_SEGMENT_BYTES {
        return Err(SegmentError::SegmentTooLarge {
            actual: encoded_length,
            maximum: MAX_SEGMENT_BYTES,
        });
    }

    let payload_start = SEGMENT_HEADER_LENGTH as u64 + index_length;
    let mut payload_offset = payload_start;
    let mut index = Vec::with_capacity(
        usize::try_from(index_length).map_err(|_| SegmentError::InvalidStructure)?,
    );
    for object in &sorted {
        index.extend_from_slice(object.id.as_bytes());
        index.push(encode_object_kind(object.kind));
        index.extend_from_slice(&[0; 3]);
        index.extend_from_slice(&payload_offset.to_be_bytes());
        let length =
            u64::try_from(object.data.len()).map_err(|_| SegmentError::InvalidStructure)?;
        index.extend_from_slice(&length.to_be_bytes());
        payload_offset = payload_offset
            .checked_add(length)
            .ok_or(SegmentError::InvalidStructure)?;
    }
    let index_checksum = sha256(&index);
    let header = encode_header(object_count, index_length, payload_length, index_checksum);
    let mut bytes = Vec::with_capacity(
        usize::try_from(encoded_length).map_err(|_| SegmentError::InvalidStructure)?,
    );
    bytes.extend_from_slice(&header);
    bytes.extend_from_slice(&index);
    for object in sorted {
        bytes.extend_from_slice(&object.data);
    }
    let checksum = sha256(&bytes);
    bytes.extend_from_slice(&checksum);
    Ok(EncodedSegment { bytes })
}

/// Validates a complete segment and every contained Git object.
///
/// # Errors
///
/// Returns an error for malformed headers or indexes, checksum mismatches,
/// invalid Git bodies, object-ID mismatches, and all configured bounds.
pub fn validate_segment(bytes: &[u8]) -> Result<SegmentIndex, SegmentError> {
    let header_bytes = bytes
        .get(..SEGMENT_HEADER_LENGTH)
        .ok_or(SegmentError::TruncatedHeader)?;
    let header = SegmentHeader::decode(header_bytes)?;
    if u64::try_from(bytes.len()).map_err(|_| SegmentError::InvalidStructure)?
        != header.segment_length()
    {
        return Err(SegmentError::InvalidStructure);
    }
    let checksum_start =
        usize::try_from(header.payload_range().end).map_err(|_| SegmentError::InvalidStructure)?;
    let stored_checksum: [u8; 32] = bytes
        .get(checksum_start..)
        .ok_or(SegmentError::InvalidStructure)?
        .try_into()
        .map_err(|_| SegmentError::InvalidStructure)?;
    if sha256(&bytes[..checksum_start]) != stored_checksum {
        return Err(SegmentError::SegmentChecksumMismatch);
    }
    let index = SegmentIndex::decode(&header, slice_u64(bytes, header.index_range())?)?;
    for location in index.locations() {
        location.validate_payload(slice_u64(bytes, location.range())?)?;
    }
    Ok(index)
}

/// Failure while validating, encoding, or locating segment data.
#[derive(Debug, Error)]
pub enum SegmentError {
    /// The Git body did not parse as its declared kind.
    #[error("invalid Git object: {0}")]
    InvalidGitObject(#[source] gix_object::decode::Error),
    /// A commit signature could not be represented by source queries.
    #[error("invalid Git commit metadata: {0}")]
    InvalidCommit(#[source] crate::commit::CommitParseError),
    /// A tree could not be represented as unambiguous canonical paths.
    #[error("invalid Git tree: {0}")]
    InvalidTree(#[source] crate::tree::TreeParseError),
    /// Git-compatible SHA-1 collision detection rejected the object.
    #[error("Git object hashing failed: {0}")]
    Sha1Collision(#[source] gix_hash::hasher::Error),
    /// One object exceeded the configured raw-body bound.
    #[error("Git object length {actual} exceeds limit {maximum}")]
    ObjectTooLarge {
        /// Raw body length.
        actual: u64,
        /// Maximum accepted raw body length.
        maximum: u64,
    },
    /// A segment contained no objects.
    #[error("segment must contain at least one object")]
    EmptySegment,
    /// A segment contained too many objects.
    #[error("segment object count {actual} exceeds limit {maximum}")]
    TooManyObjects {
        /// Object count.
        actual: usize,
        /// Maximum accepted object count.
        maximum: usize,
    },
    /// A segment exceeded the complete encoded-size bound.
    #[error("segment length {actual} exceeds limit {maximum}")]
    SegmentTooLarge {
        /// Encoded segment length.
        actual: u64,
        /// Maximum accepted encoded length.
        maximum: u64,
    },
    /// Two input objects had the same canonical object ID.
    #[error("segment contains a duplicate Git object")]
    DuplicateObject,
    /// Fewer or more than the fixed header bytes were supplied.
    #[error("segment header has the wrong length")]
    TruncatedHeader,
    /// The segment magic did not identify a Forge segment.
    #[error("invalid segment magic")]
    InvalidMagic,
    /// The segment version is not supported.
    #[error("unsupported segment version {0}")]
    UnsupportedVersion(u16),
    /// The object-hash identifier is not supported.
    #[error("unsupported object hash {0}")]
    UnsupportedHash(u8),
    /// Unsupported feature flags were present.
    #[error("unsupported segment flags {0}")]
    UnsupportedFlags(u8),
    /// Header, index, range, or integer relationships were inconsistent.
    #[error("invalid segment structure")]
    InvalidStructure,
    /// The independently fetched index failed its SHA-256 checksum.
    #[error("segment index checksum mismatch")]
    IndexChecksumMismatch,
    /// The complete segment failed its SHA-256 trailer checksum.
    #[error("segment checksum mismatch")]
    SegmentChecksumMismatch,
    /// An index entry used an unknown Git object kind.
    #[error("invalid Git object kind {0}")]
    InvalidObjectKind(u8),
    /// Range-read bytes did not match the indexed length or object ID.
    #[error("object payload does not match its index entry")]
    PayloadMismatch,
}

fn validate_git_body(kind: GitObjectKind, data: &[u8]) -> Result<(), SegmentError> {
    ObjectRef::from_bytes(data, gix_object_kind(kind), HashKind::Sha1)
        .map_err(SegmentError::InvalidGitObject)?;
    if kind == GitObjectKind::Commit {
        crate::commit::validate_commit(data).map_err(SegmentError::InvalidCommit)?;
    } else if kind == GitObjectKind::Tree {
        crate::tree::validate_tree(data).map_err(SegmentError::InvalidTree)?;
    }
    Ok(())
}

fn git_references(
    kind: GitObjectKind,
    data: &[u8],
) -> Result<Vec<GitObjectReference>, SegmentError> {
    let object = ObjectRef::from_bytes(data, gix_object_kind(kind), HashKind::Sha1)
        .map_err(SegmentError::InvalidGitObject)?;
    if kind == GitObjectKind::Commit {
        crate::commit::validate_commit(data).map_err(SegmentError::InvalidCommit)?;
    } else if kind == GitObjectKind::Tree {
        crate::tree::validate_tree(data).map_err(SegmentError::InvalidTree)?;
    }
    let references = match object {
        ObjectRef::Blob(_) => Vec::new(),
        ObjectRef::Commit(commit) => std::iter::once(reference(commit.tree(), GitObjectKind::Tree))
            .chain(
                commit
                    .parents()
                    .map(|parent| reference(parent, GitObjectKind::Commit)),
            )
            .collect(),
        ObjectRef::Tree(tree) => tree
            .entries
            .into_iter()
            .filter_map(|entry| {
                let kind = match entry.mode.kind() {
                    gix_object::tree::EntryKind::Tree => GitObjectKind::Tree,
                    gix_object::tree::EntryKind::Blob
                    | gix_object::tree::EntryKind::BlobExecutable
                    | gix_object::tree::EntryKind::Link => GitObjectKind::Blob,
                    gix_object::tree::EntryKind::Commit => return None,
                };
                Some(GitObjectReference {
                    id: sha1_id(entry.oid.as_bytes()),
                    kind,
                })
            })
            .collect(),
        ObjectRef::Tag(tag) => vec![reference(tag.target(), core_object_kind(tag.target_kind))],
    };
    Ok(references)
}

fn reference(id: gix_hash::ObjectId, kind: GitObjectKind) -> GitObjectReference {
    GitObjectReference {
        id: sha1_id(id.as_slice()),
        kind,
    }
}

const fn core_object_kind(kind: gix_object::Kind) -> GitObjectKind {
    match kind {
        gix_object::Kind::Blob => GitObjectKind::Blob,
        gix_object::Kind::Tree => GitObjectKind::Tree,
        gix_object::Kind::Commit => GitObjectKind::Commit,
        gix_object::Kind::Tag => GitObjectKind::Tag,
    }
}

fn git_object_id(kind: GitObjectKind, data: &[u8]) -> Result<GitObjectId, SegmentError> {
    let id = gix_object::compute_hash(HashKind::Sha1, gix_object_kind(kind), data)
        .map_err(SegmentError::Sha1Collision)?;
    let digest = id
        .as_slice()
        .try_into()
        .map_err(|_| SegmentError::InvalidStructure)?;
    Ok(GitObjectId::from_sha1(digest))
}

const fn encode_object_kind(kind: GitObjectKind) -> u8 {
    match kind {
        GitObjectKind::Blob => 1,
        GitObjectKind::Tree => 2,
        GitObjectKind::Commit => 3,
        GitObjectKind::Tag => 4,
    }
}

const fn decode_object_kind(encoded: u8) -> Result<GitObjectKind, SegmentError> {
    match encoded {
        1 => Ok(GitObjectKind::Blob),
        2 => Ok(GitObjectKind::Tree),
        3 => Ok(GitObjectKind::Commit),
        4 => Ok(GitObjectKind::Tag),
        _ => Err(SegmentError::InvalidObjectKind(encoded)),
    }
}

const fn gix_object_kind(kind: GitObjectKind) -> GixObjectKind {
    match kind {
        GitObjectKind::Blob => GixObjectKind::Blob,
        GitObjectKind::Tree => GixObjectKind::Tree,
        GitObjectKind::Commit => GixObjectKind::Commit,
        GitObjectKind::Tag => GixObjectKind::Tag,
    }
}

fn encode_header(
    object_count: u32,
    index_length: u64,
    payload_length: u64,
    index_checksum: [u8; 32],
) -> [u8; SEGMENT_HEADER_LENGTH] {
    let mut header = [0; SEGMENT_HEADER_LENGTH];
    header[..8].copy_from_slice(MAGIC);
    header[8..10].copy_from_slice(&SEGMENT_FORMAT_VERSION.to_be_bytes());
    header[10] = HASH_SHA1;
    header[12..16].copy_from_slice(&object_count.to_be_bytes());
    header[16..24].copy_from_slice(&index_length.to_be_bytes());
    header[24..32].copy_from_slice(&payload_length.to_be_bytes());
    header[32..].copy_from_slice(&index_checksum);
    header
}

fn total_length(index_length: u64, payload_length: u64) -> Result<u64, SegmentError> {
    (SEGMENT_HEADER_LENGTH as u64)
        .checked_add(index_length)
        .and_then(|length| length.checked_add(payload_length))
        .and_then(|length| length.checked_add(SEGMENT_CHECKSUM_LENGTH))
        .ok_or(SegmentError::InvalidStructure)
}

fn read_array<const LENGTH: usize>(
    bytes: &[u8],
    start: usize,
) -> Result<[u8; LENGTH], SegmentError> {
    bytes
        .get(start..start.saturating_add(LENGTH))
        .ok_or(SegmentError::InvalidStructure)?
        .try_into()
        .map_err(|_| SegmentError::InvalidStructure)
}

fn slice_u64(bytes: &[u8], range: Range<u64>) -> Result<&[u8], SegmentError> {
    let start = usize::try_from(range.start).map_err(|_| SegmentError::InvalidStructure)?;
    let end = usize::try_from(range.end).map_err(|_| SegmentError::InvalidStructure)?;
    bytes.get(start..end).ok_or(SegmentError::InvalidStructure)
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}
