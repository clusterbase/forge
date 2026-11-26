//! Public contract tests for the first immutable segment format.

use std::error::Error;

use forge_core as _;
use forge_objects::{
    GitObject, GitObjectKind, MAX_GIT_OBJECT_BYTES, MAX_SEGMENT_OBJECTS, SEGMENT_HEADER_LENGTH,
    SegmentError, SegmentHeader, SegmentIndex, encode_segment, parse_commit, validate_segment,
};
use futures_util as _;
use git2 as _;
use gix_actor as _;
use gix_error as _;
use gix_hash as _;
use gix_object as _;
use object_store as _;
use sha2::{Digest, Sha256};
use tempfile as _;
use thiserror as _;
use tokio as _;

type TestResult = Result<(), Box<dyn Error>>;

#[test]
fn commit_fields_preserve_git_bytes_and_parent_order() -> TestResult {
    let tree = "11".repeat(20);
    let first_parent = "22".repeat(20);
    let second_parent = "33".repeat(20);
    let mut body =
        format!("tree {tree}\nparent {first_parent}\nparent {second_parent}\nauthor ").into_bytes();
    body.extend_from_slice(b"  A\xffuthor  < author@example.com > 7 +0130\n");
    body.extend_from_slice(b"committer Committer <commit@example.com> 9 -0230\n");
    body.extend_from_slice(b"encoding ISO-8859-1\n\nmessage \xff\n");

    let commit = parse_commit(&body)?;

    assert_eq!(commit.tree_id().to_string(), tree);
    assert_eq!(
        commit
            .parent_ids()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        [first_parent, second_parent]
    );
    assert_eq!(commit.author().name(), b"  A\xffuthor ");
    assert_eq!(commit.author().email(), b" author@example.com ");
    assert_eq!(commit.author().timestamp_seconds(), 7);
    assert_eq!(commit.author().timezone_offset_seconds(), 5_400);
    assert_eq!(commit.committer().timestamp_seconds(), 9);
    assert_eq!(commit.committer().timezone_offset_seconds(), -9_000);
    assert_eq!(commit.encoding(), Some(b"ISO-8859-1".as_slice()));
    assert_eq!(commit.message(), b"message \xff\n");
    Ok(())
}

#[test]
fn real_git_graph_round_trips_through_one_segment() -> TestResult {
    let objects = real_git_graph()?;
    assert!(objects[0].references().is_empty());
    assert_eq!(objects[1].references()[0].id(), *objects[0].id());
    assert_eq!(objects[1].references()[0].kind(), GitObjectKind::Blob);
    assert_eq!(objects[2].references()[0].id(), *objects[1].id());
    assert_eq!(objects[2].references()[0].kind(), GitObjectKind::Tree);
    let encoded = encode_segment(&objects)?;

    let index = validate_segment(encoded.as_bytes())?;

    for object in &objects {
        let location = index.locate(object.id()).ok_or("object was not indexed")?;
        assert_eq!(location.kind(), object.kind());
        assert_eq!(
            &encoded.as_bytes()[usize_range(location.range())?],
            object.data()
        );
        location.validate_payload(object.data())?;
    }
    Ok(())
}

#[test]
fn independently_validated_index_locates_a_bounded_payload_range() -> TestResult {
    let objects = real_git_graph()?;
    let encoded = encode_segment(&objects)?;
    let header = SegmentHeader::decode(&encoded.as_bytes()[..SEGMENT_HEADER_LENGTH])?;
    let index = SegmentIndex::decode(
        &header,
        &encoded.as_bytes()[usize_range(header.index_range())?],
    )?;

    let commit = objects
        .iter()
        .find(|object| object.kind() == GitObjectKind::Commit)
        .ok_or("fixture has no commit")?;
    let location = index.locate(commit.id()).ok_or("commit was not indexed")?;

    assert!(location.len() < forge_objects::MAX_RANGE_BYTES);
    assert_eq!(
        &encoded.as_bytes()[usize_range(location.range())?],
        commit.data()
    );
    location.validate_payload(commit.data())?;
    Ok(())
}

#[test]
fn index_corruption_is_rejected_before_a_location_is_used() -> TestResult {
    let objects = real_git_graph()?;
    let encoded = encode_segment(&objects)?;
    let header = SegmentHeader::decode(&encoded.as_bytes()[..SEGMENT_HEADER_LENGTH])?;
    let mut index_bytes = encoded.as_bytes()[usize_range(header.index_range())?].to_vec();
    index_bytes[0] ^= 1;

    let Err(error) = SegmentIndex::decode(&header, &index_bytes) else {
        return Err("corrupt index accepted".into());
    };

    assert!(matches!(error, SegmentError::IndexChecksumMismatch));
    Ok(())
}

#[test]
fn payload_corruption_is_rejected_by_the_segment_checksum() -> TestResult {
    let objects = real_git_graph()?;
    let mut encoded = encode_segment(&objects)?.into_bytes();
    let header = SegmentHeader::decode(&encoded[..SEGMENT_HEADER_LENGTH])?;
    let payload_start = usize::try_from(header.payload_range().start)?;
    encoded[payload_start] ^= 1;

    let Err(error) = validate_segment(&encoded) else {
        return Err("corrupt segment accepted".into());
    };

    assert!(matches!(error, SegmentError::SegmentChecksumMismatch));
    Ok(())
}

#[test]
fn malformed_git_object_is_rejected_before_encoding() -> TestResult {
    let Err(error) = GitObject::new(GitObjectKind::Commit, b"not a commit".to_vec()) else {
        return Err("malformed commit accepted".into());
    };

    assert!(matches!(error, SegmentError::InvalidGitObject(_)));
    Ok(())
}

#[test]
fn ambiguous_tree_is_rejected_before_encoding() {
    let mut body = b"100644 a/b\0".to_vec();
    body.extend_from_slice(&[0x11; 20]);

    let result = GitObject::new(GitObjectKind::Tree, body);

    assert!(
        matches!(result, Err(SegmentError::InvalidTree(_))),
        "unexpected result: {result:?}"
    );
}

#[test]
fn commit_with_unrepresentable_signature_time_is_rejected_before_encoding() -> TestResult {
    let tree = "11".repeat(20);
    let body = format!(
        "tree {tree}\nauthor Author <author@example.com>\ncommitter Committer <commit@example.com> 1 +0000\n\nmessage\n"
    )
    .into_bytes();

    let Err(error) = GitObject::new(GitObjectKind::Commit, body) else {
        return Err("commit with an unrepresentable author time was accepted".into());
    };

    assert!(matches!(error, SegmentError::InvalidCommit(_)));
    Ok(())
}

#[test]
fn empty_blob_uses_the_canonical_git_id_and_zero_length_location() -> TestResult {
    let blob = GitObject::new(GitObjectKind::Blob, Vec::new())?;
    assert_eq!(
        blob.id().to_string(),
        "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"
    );

    let encoded = encode_segment(&[blob])?;
    let index = validate_segment(encoded.as_bytes())?;
    let id = GitObject::new(GitObjectKind::Blob, Vec::new())?;
    let location = index.locate(id.id()).ok_or("empty blob was not indexed")?;

    assert!(location.is_empty());
    location.validate_payload(&[])?;
    Ok(())
}

#[test]
fn encoding_is_deterministic_regardless_of_input_order() -> TestResult {
    let forward = real_git_graph()?;
    let mut reverse = real_git_graph()?;
    reverse.reverse();

    assert_eq!(
        encode_segment(&forward)?.as_bytes(),
        encode_segment(&reverse)?.as_bytes()
    );
    Ok(())
}

#[test]
fn duplicate_object_ids_are_rejected() -> TestResult {
    let first = GitObject::new(GitObjectKind::Blob, b"same".to_vec())?;
    let second = GitObject::new(GitObjectKind::Blob, b"same".to_vec())?;

    let Err(error) = encode_segment(&[first, second]) else {
        return Err("duplicate object accepted".into());
    };

    assert!(matches!(error, SegmentError::DuplicateObject));
    Ok(())
}

#[test]
fn object_size_bound_is_enforced_before_hashing() -> TestResult {
    let Err(error) = GitObject::new(
        GitObjectKind::Blob,
        vec![0; usize::try_from(MAX_GIT_OBJECT_BYTES.saturating_add(1))?],
    ) else {
        return Err("oversized object accepted".into());
    };

    assert!(matches!(
        error,
        SegmentError::ObjectTooLarge { actual, maximum }
            if actual == MAX_GIT_OBJECT_BYTES + 1 && maximum == MAX_GIT_OBJECT_BYTES
    ));
    Ok(())
}

#[test]
fn header_rejects_unsupported_versions() -> TestResult {
    let objects = real_git_graph()?;
    let mut encoded = encode_segment(&objects)?.into_bytes();
    encoded[8..10].copy_from_slice(&2_u16.to_be_bytes());

    let Err(error) = SegmentHeader::decode(&encoded[..SEGMENT_HEADER_LENGTH]) else {
        return Err("unsupported version accepted".into());
    };

    assert!(matches!(error, SegmentError::UnsupportedVersion(2)));
    Ok(())
}

#[test]
fn header_bounds_object_count_before_index_allocation() -> TestResult {
    let objects = real_git_graph()?;
    let mut encoded = encode_segment(&objects)?.into_bytes();
    let excessive = u32::try_from(MAX_SEGMENT_OBJECTS + 1)?;
    encoded[12..16].copy_from_slice(&excessive.to_be_bytes());

    let Err(error) = SegmentHeader::decode(&encoded[..SEGMENT_HEADER_LENGTH]) else {
        return Err("excessive object count accepted".into());
    };

    assert!(matches!(
        error,
        SegmentError::TooManyObjects { actual, maximum }
            if actual == MAX_SEGMENT_OBJECTS + 1 && maximum == MAX_SEGMENT_OBJECTS
    ));
    Ok(())
}

#[test]
fn header_bounds_total_segment_length_before_allocation() -> TestResult {
    let objects = real_git_graph()?;
    let mut encoded = encode_segment(&objects)?.into_bytes();
    encoded[24..32].copy_from_slice(&forge_objects::MAX_SEGMENT_BYTES.to_be_bytes());

    let Err(error) = SegmentHeader::decode(&encoded[..SEGMENT_HEADER_LENGTH]) else {
        return Err("oversized segment header accepted".into());
    };

    assert!(matches!(error, SegmentError::SegmentTooLarge { .. }));
    Ok(())
}

#[test]
fn structurally_invalid_ranges_are_rejected_after_valid_checksums() -> TestResult {
    let objects = real_git_graph()?;
    let mut encoded = encode_segment(&objects)?.into_bytes();
    let header = SegmentHeader::decode(&encoded[..SEGMENT_HEADER_LENGTH])?;
    let index = usize_range(header.index_range())?;
    let offset = index.start + 24;
    encoded[offset..offset + 8].copy_from_slice(&0_u64.to_be_bytes());
    refresh_checksums(&mut encoded, index)?;

    let Err(error) = validate_segment(&encoded) else {
        return Err("invalid payload range accepted".into());
    };

    assert!(matches!(error, SegmentError::InvalidStructure));
    Ok(())
}

#[test]
fn duplicate_index_ids_are_rejected_after_valid_checksums() -> TestResult {
    let objects = real_git_graph()?;
    let mut encoded = encode_segment(&objects)?.into_bytes();
    let header = SegmentHeader::decode(&encoded[..SEGMENT_HEADER_LENGTH])?;
    let index = usize_range(header.index_range())?;
    let entry_length = (index.end - index.start) / header.object_count();
    let first_id: [u8; 20] = encoded[index.start..index.start + 20]
        .try_into()
        .map_err(|_| SegmentError::InvalidStructure)?;
    let second_id = index.start + entry_length;
    encoded[second_id..second_id + 20].copy_from_slice(&first_id);
    refresh_checksums(&mut encoded, index)?;

    let Err(error) = validate_segment(&encoded) else {
        return Err("duplicate index IDs accepted".into());
    };

    assert!(matches!(error, SegmentError::InvalidStructure));
    Ok(())
}

#[test]
fn payload_with_recomputed_segment_checksum_still_must_match_object_id() -> TestResult {
    let objects = real_git_graph()?;
    let mut encoded = encode_segment(&objects)?.into_bytes();
    let header = SegmentHeader::decode(&encoded[..SEGMENT_HEADER_LENGTH])?;
    let index = SegmentIndex::decode(&header, &encoded[usize_range(header.index_range())?])?;
    let blob = objects
        .iter()
        .find(|object| object.kind() == GitObjectKind::Blob)
        .ok_or("fixture has no blob")?;
    let payload = usize_range(
        index
            .locate(blob.id())
            .ok_or("blob was not indexed")?
            .range(),
    )?;
    encoded[payload.start] ^= 1;
    refresh_segment_checksum(&mut encoded)?;

    let Err(error) = validate_segment(&encoded) else {
        return Err("payload with wrong object ID accepted".into());
    };

    assert!(matches!(error, SegmentError::PayloadMismatch));
    Ok(())
}

fn real_git_graph() -> Result<Vec<GitObject>, SegmentError> {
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

fn usize_range(range: std::ops::Range<u64>) -> Result<std::ops::Range<usize>, SegmentError> {
    Ok(
        usize::try_from(range.start).map_err(|_| SegmentError::InvalidStructure)?
            ..usize::try_from(range.end).map_err(|_| SegmentError::InvalidStructure)?,
    )
}

fn refresh_checksums(
    encoded: &mut [u8],
    index: std::ops::Range<usize>,
) -> Result<(), SegmentError> {
    let checksum: [u8; 32] =
        Sha256::digest(encoded.get(index).ok_or(SegmentError::InvalidStructure)?).into();
    encoded[32..SEGMENT_HEADER_LENGTH].copy_from_slice(&checksum);
    refresh_segment_checksum(encoded)
}

fn refresh_segment_checksum(encoded: &mut [u8]) -> Result<(), SegmentError> {
    let checksum_start = encoded
        .len()
        .checked_sub(32)
        .ok_or(SegmentError::InvalidStructure)?;
    let checksum: [u8; 32] = Sha256::digest(&encoded[..checksum_start]).into();
    encoded[checksum_start..].copy_from_slice(&checksum);
    Ok(())
}
