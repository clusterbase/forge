//! Immutable Git object storage, segments, and indexes.

mod commit;
mod merge;
mod object_store;
mod segment;
mod tree;

pub use commit::{CommitParseError, GitSignature, ParsedCommit, parse_commit};
pub use merge::{MergeError, merge_commits};
pub use object_store::{
    ImmutableObjectStore, MAX_RANGE_BYTES, ObjectChecksum, ObjectStoreConfig, ObjectStoreError,
};
pub use segment::{
    EncodedSegment, GitObject, GitObjectId, GitObjectKind, GitObjectReference,
    MAX_GIT_OBJECT_BYTES, MAX_SEGMENT_BYTES, MAX_SEGMENT_OBJECTS, ObjectLocation,
    SEGMENT_FORMAT_VERSION, SEGMENT_HEADER_LENGTH, SegmentError, SegmentHeader, SegmentIndex,
    encode_segment, validate_object_payload, validate_segment,
};
pub use tree::{GitTreeEntry, GitTreeEntryKind, TreeParseError, parse_tree};

const fn sha1_id(bytes: &[u8]) -> GitObjectId {
    let mut digest = [0; 20];
    digest.copy_from_slice(bytes);
    GitObjectId::from_sha1(digest)
}
