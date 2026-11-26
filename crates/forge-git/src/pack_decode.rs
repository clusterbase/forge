use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
};

use forge_core::{
    GitObjectId, GitObjectKind, MAX_GIT_OBJECT_BYTES, MAX_SEGMENT_BYTES, MAX_SEGMENT_OBJECTS,
};
use gix_pack::data::decode::entry::ResolvedBase;

use crate::{PackObject, gix_object_kind};

/// One object decoded and validated from a received Git pack.
#[derive(Debug, Eq, PartialEq)]
pub struct ReceivedObject {
    id: GitObjectId,
    kind: GitObjectKind,
    body: Vec<u8>,
}

impl ReceivedObject {
    /// Returns the collision-checked Git object identifier.
    #[must_use]
    pub const fn id(&self) -> GitObjectId {
        self.id
    }

    /// Returns the decoded Git object kind.
    #[must_use]
    pub const fn kind(&self) -> GitObjectKind {
        self.kind
    }

    /// Returns the decoded Git object body.
    #[must_use]
    pub fn body(&self) -> &[u8] {
        &self.body
    }

    /// Consumes the validated object into its kind and body.
    #[must_use]
    pub fn into_kind_and_body(self) -> (GitObjectKind, Vec<u8>) {
        (self.kind, self.body)
    }
}

/// Decodes one bounded Git pack, resolving thin-pack bases from `bases`.
///
/// # Errors
///
/// Rejects malformed packs, invalid objects, unresolved deltas, and any input
/// or decoded output beyond Forge's fixed publication bounds.
pub fn decode_receive_pack(
    pack: &[u8],
    bases: &[PackObject<'_>],
) -> Result<Vec<ReceivedObject>, PackDecodeError> {
    if u64::try_from(pack.len()).unwrap_or(u64::MAX) > MAX_SEGMENT_BYTES
        || bases.len() > MAX_SEGMENT_OBJECTS
    {
        return Err(PackDecodeError::PackTooLarge);
    }

    let scanned = scan_pack(pack)?;
    let bases = validate_bases(bases)?;
    decode_entries(&scanned.file, scanned.entries, &bases)
}

struct ScannedPack<'a> {
    file: gix_pack::data::File<&'a [u8]>,
    entries: Vec<gix_pack::data::Entry>,
}

fn scan_pack(pack: &[u8]) -> Result<ScannedPack<'_>, PackDecodeError> {
    let file = gix_pack::data::File::from_data(pack, PathBuf::new(), gix_hash::Kind::Sha1)
        .map_err(git_error)?
        .with_alloc_limit_bytes(Some(max_object_bytes()?));
    if file.version() != gix_pack::data::Version::V2 {
        return Err(PackDecodeError::UnsupportedVersion);
    }
    let object_count = usize::try_from(file.num_objects()).unwrap_or(usize::MAX);
    if object_count > MAX_SEGMENT_OBJECTS {
        return Err(PackDecodeError::PackTooLarge);
    }

    let mut entries = Vec::with_capacity(object_count);
    let mut pack_offset = 12_u64;
    let mut decompressed_bytes = 0_u64;
    let mut scan_inflate = gix_zlib::Inflate::default();
    for _ in 0..object_count {
        let entry = file.entry(pack_offset).map_err(git_error)?;
        decompressed_bytes = decompressed_bytes
            .checked_add(entry.decompressed_size)
            .ok_or(PackDecodeError::PackTooLarge)?;
        if decompressed_bytes > MAX_SEGMENT_BYTES {
            return Err(PackDecodeError::PackTooLarge);
        }
        let decompressed_size =
            usize::try_from(entry.decompressed_size).map_err(|_| PackDecodeError::PackTooLarge)?;
        if u64::try_from(decompressed_size).unwrap_or(u64::MAX) > MAX_GIT_OBJECT_BYTES {
            return Err(PackDecodeError::PackTooLarge);
        }
        let mut decompressed = vec![0; decompressed_size];
        let compressed_size = file
            .decompress_entry(&entry, &mut scan_inflate, &mut decompressed)
            .map_err(git_error)?;
        pack_offset = entry
            .data_offset
            .checked_add(u64::try_from(compressed_size).unwrap_or(u64::MAX))
            .ok_or(PackDecodeError::InvalidPack)?;
        entries.push(entry);
    }
    if pack_offset != u64::try_from(file.pack_end()).unwrap_or(u64::MAX) {
        return Err(PackDecodeError::InvalidPack);
    }
    verify_pack_checksum(pack, file.pack_end())?;
    Ok(ScannedPack { file, entries })
}

fn decode_entries(
    file: &gix_pack::data::File<&[u8]>,
    entries: Vec<gix_pack::data::Entry>,
    bases: &BTreeMap<GitObjectId, ValidatedBase<'_>>,
) -> Result<Vec<ReceivedObject>, PackDecodeError> {
    let object_count = entries.len();
    let maximum_attempts = object_count.saturating_mul(2);
    let mut attempts = 0_usize;
    let mut ready = VecDeque::from(entries);
    let mut waiting: BTreeMap<GitObjectId, Vec<gix_pack::data::Entry>> = BTreeMap::new();
    let mut resolved_entries: BTreeMap<GitObjectId, gix_pack::data::Entry> = BTreeMap::new();
    let mut decoded = Vec::with_capacity(object_count);
    let mut total_bytes = 0_u64;
    let mut inflate = gix_zlib::Inflate::default();
    let mut cache = DecodeCache::default();

    while let Some(entry) = ready.pop_front() {
        attempts += 1;
        if attempts > maximum_attempts {
            return Err(PackDecodeError::PackTooComplex);
        }
        let mut body = Vec::new();
        let resolve = |id: &gix_hash::oid, out: &mut Vec<u8>| {
            let id = sha1_id(id.as_bytes());
            if let Some(entry) = resolved_entries.get(&id) {
                return Ok(Some(ResolvedBase::InPack(entry.clone())));
            }
            Ok(bases.get(&id).map(|base| {
                out.clear();
                out.extend_from_slice(base.body);
                ResolvedBase::OutOfPack {
                    kind: base.kind,
                    end: out.len(),
                }
            }))
        };
        let outcome =
            match file.decode_entry(entry.clone(), &mut body, &mut inflate, &resolve, &mut cache) {
                Ok(outcome) => outcome,
                Err(error) => {
                    let Some(gix_pack::data::decode::DeltaBaseUnresolved(id)) =
                        error.downcast_any_ref()
                    else {
                        return Err(git_error(error));
                    };
                    waiting
                        .entry(sha1_id(id.as_bytes()))
                        .or_default()
                        .push(entry);
                    continue;
                }
            };
        let length = u64::try_from(body.len()).unwrap_or(u64::MAX);
        total_bytes = total_bytes
            .checked_add(length)
            .ok_or(PackDecodeError::PackTooLarge)?;
        if length > MAX_GIT_OBJECT_BYTES || total_bytes > MAX_SEGMENT_BYTES {
            return Err(PackDecodeError::PackTooLarge);
        }
        let object = validated_object(outcome.kind, body)?;
        if resolved_entries.insert(object.id, entry).is_some() {
            return Err(PackDecodeError::DuplicateObject(object.id));
        }
        if let Some(dependents) = waiting.remove(&object.id) {
            ready.extend(dependents);
        }
        decoded.push(object);
    }
    if !waiting.is_empty() {
        return Err(PackDecodeError::MissingBases(waiting.into_keys().collect()));
    }
    Ok(decoded)
}

fn validated_object(
    kind: gix_object::Kind,
    body: Vec<u8>,
) -> Result<ReceivedObject, PackDecodeError> {
    let data = gix_object::Data::new(&body, kind, gix_hash::Kind::Sha1);
    data.decode().map_err(|_| PackDecodeError::InvalidObject)?;
    let id = gix_object::compute_hash(gix_hash::Kind::Sha1, kind, &body).map_err(git_error)?;
    Ok(ReceivedObject {
        id: sha1_id(id.as_bytes()),
        kind: object_kind(kind),
        body,
    })
}

struct ValidatedBase<'a> {
    kind: gix_object::Kind,
    body: &'a [u8],
}

fn validate_bases<'a>(
    bases: &'a [PackObject<'a>],
) -> Result<BTreeMap<GitObjectId, ValidatedBase<'a>>, PackDecodeError> {
    let mut validated = BTreeMap::new();
    let mut total = 0_u64;
    for base in bases {
        let length = u64::try_from(base.body().len()).unwrap_or(u64::MAX);
        total = total
            .checked_add(length)
            .ok_or(PackDecodeError::PackTooLarge)?;
        if length > MAX_GIT_OBJECT_BYTES || total > MAX_SEGMENT_BYTES {
            return Err(PackDecodeError::PackTooLarge);
        }
        let kind = gix_object_kind(base.kind());
        let data = gix_object::Data::new(base.body(), kind, gix_hash::Kind::Sha1);
        data.decode().map_err(|_| PackDecodeError::InvalidObject)?;
        let actual =
            gix_object::compute_hash(gix_hash::Kind::Sha1, kind, base.body()).map_err(git_error)?;
        if actual.as_bytes() != base.id().as_bytes() {
            return Err(PackDecodeError::InvalidBase(base.id()));
        }
        if validated
            .insert(
                base.id(),
                ValidatedBase {
                    kind,
                    body: base.body(),
                },
            )
            .is_some()
        {
            return Err(PackDecodeError::DuplicateObject(base.id()));
        }
    }
    Ok(validated)
}

#[derive(Default)]
struct DecodeCache {
    entries: BTreeMap<(u32, u64), CachedEntry>,
    bytes: u64,
}

struct CachedEntry {
    kind: gix_object::Kind,
    compressed_size: usize,
    body: Vec<u8>,
}

impl gix_pack::cache::DecodeEntry for DecodeCache {
    fn put(
        &mut self,
        pack_id: u32,
        offset: u64,
        data: &[u8],
        kind: gix_object::Kind,
        compressed_size: usize,
    ) {
        let length = u64::try_from(data.len()).unwrap_or(u64::MAX);
        if self.bytes.saturating_add(length) <= MAX_SEGMENT_BYTES {
            self.bytes += length;
            self.entries.insert(
                (pack_id, offset),
                CachedEntry {
                    kind,
                    compressed_size,
                    body: data.to_vec(),
                },
            );
        }
    }

    fn get(
        &mut self,
        pack_id: u32,
        offset: u64,
        out: &mut Vec<u8>,
    ) -> Option<(gix_object::Kind, usize)> {
        self.entries.get(&(pack_id, offset)).map(|entry| {
            out.clear();
            out.extend_from_slice(&entry.body);
            (entry.kind, entry.compressed_size)
        })
    }
}

fn max_object_bytes() -> Result<usize, PackDecodeError> {
    usize::try_from(MAX_GIT_OBJECT_BYTES).map_err(|_| PackDecodeError::PackTooLarge)
}

fn verify_pack_checksum(pack: &[u8], pack_end: usize) -> Result<(), PackDecodeError> {
    let expected = pack.get(pack_end..).ok_or(PackDecodeError::InvalidPack)?;
    let mut hasher = gix_hash::hasher(gix_hash::Kind::Sha1);
    hasher.update(&pack[..pack_end]);
    let actual = hasher.try_finalize().map_err(git_error)?;
    if actual.as_bytes() != expected {
        return Err(PackDecodeError::InvalidPack);
    }
    Ok(())
}

const fn object_kind(kind: gix_object::Kind) -> GitObjectKind {
    match kind {
        gix_object::Kind::Blob => GitObjectKind::Blob,
        gix_object::Kind::Tree => GitObjectKind::Tree,
        gix_object::Kind::Commit => GitObjectKind::Commit,
        gix_object::Kind::Tag => GitObjectKind::Tag,
    }
}

const fn sha1_id(bytes: &[u8]) -> GitObjectId {
    let mut digest = [0; 20];
    digest.copy_from_slice(bytes);
    GitObjectId::from_sha1(digest)
}

fn git_error(error: impl std::fmt::Display) -> PackDecodeError {
    PackDecodeError::Git(error.to_string())
}

/// Failure to decode and validate a received Git pack.
#[derive(Debug, thiserror::Error)]
pub enum PackDecodeError {
    /// The bytes did not form a valid, checksummed Git pack.
    #[error("invalid Git pack")]
    InvalidPack,
    /// Git pack version is recognized but unsupported for publication.
    #[error("unsupported Git pack version")]
    UnsupportedVersion,
    /// Pack input or decoded output exceeded a fixed resource bound.
    #[error("Git pack exceeds a fixed resource bound")]
    PackTooLarge,
    /// Delta dependencies exceeded the fixed linear decode-work budget.
    #[error("Git pack exceeds its delta-complexity bound")]
    PackTooComplex,
    /// Thin-pack deltas refer to objects Forge must load first.
    #[error("Git pack requires missing base objects {0:?}")]
    MissingBases(Vec<GitObjectId>),
    /// A supplied thin-pack base did not match its claimed identity.
    #[error("Git pack base {0} did not match its object identity")]
    InvalidBase(GitObjectId),
    /// The pack repeated one object identity.
    #[error("Git pack contains duplicate object {0}")]
    DuplicateObject(GitObjectId),
    /// A decoded body did not obey the grammar for its Git object kind.
    #[error("Git pack contains an invalid Git object")]
    InvalidObject,
    /// A Git library rejected pack structure or integrity.
    #[error("Git pack operation failed: {0}")]
    Git(String),
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, io::Write};

    use super::*;
    use crate::encode_initial_response;

    #[test]
    fn receives_an_encoded_git_object() -> Result<(), Box<dyn std::error::Error>> {
        let body = b"hello from push\n";
        let id = git_object_id(GitObjectKind::Blob, body)?;
        let response = encode_initial_response(&[PackObject::new(id, GitObjectKind::Blob, body)])?;
        let pack = response
            .strip_prefix(b"0008NAK\n")
            .ok_or("upload-pack response omitted NAK")?;

        let objects = decode_receive_pack(pack, &[])?;

        assert_eq!(objects.len(), 1);
        assert_eq!(objects[0].id(), id);
        assert_eq!(objects[0].kind(), GitObjectKind::Blob);
        assert_eq!(objects[0].body(), body);
        Ok(())
    }

    #[test]
    fn rejects_a_corrupt_pack_trailer() -> Result<(), Box<dyn std::error::Error>> {
        let body = b"checksummed\n";
        let id = git_object_id(GitObjectKind::Blob, body)?;
        let response = encode_initial_response(&[PackObject::new(id, GitObjectKind::Blob, body)])?;
        let mut pack = response
            .strip_prefix(b"0008NAK\n")
            .ok_or("upload-pack response omitted NAK")?
            .to_vec();
        let last = pack.last_mut().ok_or("pack omitted trailer")?;
        *last ^= 1;

        assert!(matches!(
            decode_receive_pack(&pack, &[]),
            Err(PackDecodeError::InvalidPack)
        ));
        Ok(())
    }

    #[test]
    fn rejects_hostile_pack_metadata_before_decoding() -> Result<(), Box<dyn std::error::Error>> {
        let excessive_count = u32::try_from(MAX_SEGMENT_OBJECTS + 1)?;
        let count_pack = empty_pack(2, excessive_count)?;
        assert!(matches!(
            decode_receive_pack(&count_pack, &[]),
            Err(PackDecodeError::PackTooLarge)
        ));

        let mut oversized_object = pack_header(2, 1);
        gix_pack::data::entry::Header::Blob
            .write_to(MAX_GIT_OBJECT_BYTES + 1, &mut oversized_object)?;
        oversized_object.resize(32, 0);
        assert!(matches!(
            decode_receive_pack(&oversized_object, &[]),
            Err(PackDecodeError::PackTooLarge)
        ));

        assert!(matches!(
            decode_receive_pack(&empty_pack(3, 0)?, &[]),
            Err(PackDecodeError::UnsupportedVersion)
        ));
        Ok(())
    }

    #[test]
    fn aggregate_scan_work_is_rejected_before_the_next_inflate()
    -> Result<(), Box<dyn std::error::Error>> {
        let body = vec![0; usize::try_from(MAX_GIT_OBJECT_BYTES)?];
        let compressed = compress(&body)?;
        let mut pack = pack_header(2, 9);
        for _ in 0..8 {
            gix_pack::data::entry::Header::Blob.write_to(MAX_GIT_OBJECT_BYTES, &mut pack)?;
            pack.extend_from_slice(&compressed);
        }
        gix_pack::data::entry::Header::Blob.write_to(1, &mut pack)?;
        pack.extend_from_slice(&[0; 20]);

        assert!(matches!(
            decode_receive_pack(&pack, &[]),
            Err(PackDecodeError::PackTooLarge)
        ));
        Ok(())
    }

    #[test]
    fn reverse_ref_delta_chain_resolves_with_linear_attempts()
    -> Result<(), Box<dyn std::error::Error>> {
        let bodies = [b"a".as_slice(), b"b", b"c", b"d"];
        let ids = bodies
            .iter()
            .map(|body| git_object_id(GitObjectKind::Blob, body))
            .collect::<Result<Vec<_>, _>>()?;
        let mut pack = pack_header(2, u32::try_from(bodies.len())?);
        for index in 0..bodies.len() - 1 {
            let base = gix_hash::ObjectId::from_bytes_or_panic(ids[index + 1].as_bytes());
            append_entry(
                &mut pack,
                gix_pack::data::entry::Header::RefDelta { base_id: base },
                &[1, 1, 1, bodies[index][0]],
            )?;
        }
        append_entry(&mut pack, gix_pack::data::entry::Header::Blob, bodies[3])?;
        finish_pack(&mut pack)?;

        let objects = decode_receive_pack(&pack, &[])?;
        let actual = objects
            .iter()
            .map(ReceivedObject::id)
            .collect::<BTreeSet<_>>();

        assert_eq!(actual, ids.into_iter().collect());
        Ok(())
    }

    #[test]
    fn thin_ref_delta_chain_resolves_from_only_its_published_root()
    -> Result<(), Box<dyn std::error::Error>> {
        let bodies = [b"a".as_slice(), b"b", b"c"];
        let ids = bodies
            .iter()
            .map(|body| git_object_id(GitObjectKind::Blob, body))
            .collect::<Result<Vec<_>, _>>()?;
        let mut pack = pack_header(2, 2);
        for index in 0..2 {
            let base = gix_hash::ObjectId::from_bytes_or_panic(ids[index + 1].as_bytes());
            append_entry(
                &mut pack,
                gix_pack::data::entry::Header::RefDelta { base_id: base },
                &[1, 1, 1, bodies[index][0]],
            )?;
        }
        finish_pack(&mut pack)?;

        let missing = decode_receive_pack(&pack, &[]);
        let mut expected_missing = vec![ids[1], ids[2]];
        expected_missing.sort_unstable();
        assert!(
            matches!(
                missing,
                Err(PackDecodeError::MissingBases(ref missing))
                    if missing == &expected_missing
            ),
            "thin chain reported unexpected bases: {missing:?}"
        );
        let objects = decode_receive_pack(
            &pack,
            &[PackObject::new(ids[2], GitObjectKind::Blob, bodies[2])],
        )?;

        assert_eq!(objects.len(), 2);
        assert!(objects.iter().any(|object| object.id() == ids[0]));
        assert!(objects.iter().any(|object| object.id() == ids[1]));
        Ok(())
    }

    #[test]
    fn rejects_invalid_object_bodies_and_base_identities() -> Result<(), Box<dyn std::error::Error>>
    {
        let body = b"not a commit";
        let id = git_object_id(GitObjectKind::Commit, body)?;
        let response =
            encode_initial_response(&[PackObject::new(id, GitObjectKind::Commit, body)])?;
        let pack = response
            .strip_prefix(b"0008NAK\n")
            .ok_or("upload-pack response omitted NAK")?;
        assert!(matches!(
            decode_receive_pack(pack, &[]),
            Err(PackDecodeError::InvalidObject)
        ));

        let bad_base = PackObject::new(
            GitObjectId::from_sha1([0; 20]),
            GitObjectKind::Blob,
            b"base",
        );
        assert!(matches!(
            decode_receive_pack(&empty_pack(2, 0)?, &[bad_base]),
            Err(PackDecodeError::InvalidBase(_))
        ));
        Ok(())
    }

    fn empty_pack(version: u32, object_count: u32) -> Result<Vec<u8>, PackDecodeError> {
        let mut pack = pack_header(version, object_count);
        finish_pack(&mut pack)?;
        Ok(pack)
    }

    fn finish_pack(pack: &mut Vec<u8>) -> Result<(), PackDecodeError> {
        let mut hasher = gix_hash::hasher(gix_hash::Kind::Sha1);
        hasher.update(pack);
        pack.extend_from_slice(hasher.try_finalize().map_err(git_error)?.as_bytes());
        Ok(())
    }

    fn append_entry(
        pack: &mut Vec<u8>,
        header: gix_pack::data::entry::Header,
        body: &[u8],
    ) -> Result<(), std::io::Error> {
        header.write_to(u64::try_from(body.len()).unwrap_or(u64::MAX), pack)?;
        pack.extend_from_slice(&compress(body)?);
        Ok(())
    }

    fn compress(body: &[u8]) -> Result<Vec<u8>, std::io::Error> {
        let mut writer =
            gix_zlib::stream::deflate::Write::new(Vec::new(), gix_zlib::Compression::DEFAULT);
        writer.write_all(body)?;
        writer.flush()?;
        Ok(writer.into_inner())
    }

    fn pack_header(version: u32, object_count: u32) -> Vec<u8> {
        let mut pack = b"PACK".to_vec();
        pack.extend_from_slice(&version.to_be_bytes());
        pack.extend_from_slice(&object_count.to_be_bytes());
        pack
    }

    fn git_object_id(kind: GitObjectKind, body: &[u8]) -> Result<GitObjectId, gix_error::Error> {
        let id = gix_object::compute_hash(gix_hash::Kind::Sha1, gix_object_kind(kind), body)?;
        let mut digest = [0; 20];
        digest.copy_from_slice(id.as_slice());
        Ok(GitObjectId::from_sha1(digest))
    }
}
