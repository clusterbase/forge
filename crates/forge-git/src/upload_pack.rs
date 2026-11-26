use std::{borrow::Cow, collections::BTreeSet, io::Read, io::Write};

use flate2::read::GzDecoder;
use forge_core::{
    GitObjectId, GitObjectKind, MAX_GIT_OBJECT_BYTES, MAX_IMPORT_BYTES, MAX_IMPORT_OBJECTS,
    MAX_REPOSITORY_REFS, MAX_SEGMENT_BYTES, MAX_SEGMENT_OBJECTS,
};
use gix_packetline::{PacketLineRef, decode};

use crate::gix_object_kind;

const MAX_UPLOAD_PACK_WANTS: usize = MAX_REPOSITORY_REFS;
const MAX_UPLOAD_PACK_HAVES: usize = 4_096;
const PACKET_PREFIX_BYTES: usize = 4;
const OBJECT_ID_HEX_BYTES: usize = 40;
const WANT_COMMAND_BYTES: usize = PACKET_PREFIX_BYTES + 5 + OBJECT_ID_HEX_BYTES + 1;
const HAVE_COMMAND_BYTES: usize = PACKET_PREFIX_BYTES + 5 + OBJECT_ID_HEX_BYTES + 1;
const REQUEST_CONTROL_AND_CAPABILITY_BYTES: usize = 4 * 1024;
/// Maximum accepted bytes in one protocol-v0 upload-pack request.
pub const MAX_UPLOAD_PACK_REQUEST_BYTES: usize = MAX_UPLOAD_PACK_WANTS * WANT_COMMAND_BYTES
    + MAX_UPLOAD_PACK_HAVES * HAVE_COMMAND_BYTES
    + REQUEST_CONTROL_AND_CAPABILITY_BYTES;
const MAX_FETCH_PACK_BYTES: usize = 65 * 1024 * 1024;
const MAX_LARGE_PACK_RESPONSE_BYTES: u64 =
    MAX_IMPORT_BYTES + MAX_IMPORT_BYTES / 100 + MAX_IMPORT_OBJECTS as u64 * 64 + 1024;

/// One owned Git object supplied to large-pack generation.
pub struct OwnedPackObject {
    id: GitObjectId,
    kind: GitObjectKind,
    body: Vec<u8>,
}

impl OwnedPackObject {
    /// Creates one owned pack input. Encoding verifies its identity and bounds.
    #[must_use]
    pub const fn new(id: GitObjectId, kind: GitObjectKind, body: Vec<u8>) -> Self {
        Self { id, kind, body }
    }
}

/// Stateless response that asks a client for its next have round.
pub const UPLOAD_PACK_NEGOTIATION_RESPONSE: &[u8] = b"0008NAK\n";

/// One validated Git object supplied to initial pack generation.
#[derive(Clone, Copy)]
pub struct PackObject<'a> {
    id: GitObjectId,
    kind: GitObjectKind,
    body: &'a [u8],
}

impl<'a> PackObject<'a> {
    /// Creates one pack input. Encoding verifies its identity and bounds.
    #[must_use]
    pub const fn new(id: GitObjectId, kind: GitObjectKind, body: &'a [u8]) -> Self {
        Self { id, kind, body }
    }

    pub(crate) const fn id(&self) -> GitObjectId {
        self.id
    }

    pub(crate) const fn kind(&self) -> GitObjectKind {
        self.kind
    }

    pub(crate) const fn body(&self) -> &'a [u8] {
        self.body
    }
}

/// A bounded, complete protocol-v0 fetch request.
#[derive(Debug, Eq, PartialEq)]
pub struct UploadPackRequest {
    wants: Vec<GitObjectId>,
    done: bool,
}

impl UploadPackRequest {
    /// Decodes and parses one smart-HTTP request body.
    ///
    /// # Errors
    ///
    /// Rejects unsupported content encodings, invalid compression, or any
    /// decoded request rejected by [`Self::parse`].
    pub fn parse_http(
        input: &[u8],
        content_encoding: Option<&str>,
        advertised_roots: &BTreeSet<GitObjectId>,
    ) -> Result<Self, UploadPackError> {
        let body = match content_encoding {
            None => Cow::Borrowed(input),
            Some(encoding) if encoding.eq_ignore_ascii_case("identity") => Cow::Borrowed(input),
            Some(encoding) if encoding.eq_ignore_ascii_case("gzip") => {
                Cow::Owned(decode_gzip(input)?)
            }
            Some(_) => return Err(UploadPackError::UnsupportedContentEncoding),
        };
        Self::parse(&body, advertised_roots)
    }

    /// Parses a request whose wants must be advertised roots.
    ///
    /// # Errors
    ///
    /// Rejects oversized, malformed, unsupported, or unauthorized requests.
    pub fn parse(
        input: &[u8],
        advertised_roots: &BTreeSet<GitObjectId>,
    ) -> Result<Self, UploadPackError> {
        if input.len() > MAX_UPLOAD_PACK_REQUEST_BYTES {
            return Err(UploadPackError::RequestTooLarge);
        }
        let mut remaining = input;
        let mut wants = Vec::new();
        let mut seen_wants = BTreeSet::new();
        let mut haves = BTreeSet::new();
        let mut flushed = false;
        let mut done = false;
        let mut request_end = false;
        while !remaining.is_empty() {
            let decode::Stream::Complete {
                line,
                bytes_consumed,
            } = decode::streaming(remaining).map_err(git_error)?
            else {
                return Err(UploadPackError::MalformedRequest);
            };
            remaining = &remaining[bytes_consumed..];
            match line {
                PacketLineRef::Data(line) if !flushed => {
                    let arguments = line
                        .strip_prefix(b"want ")
                        .ok_or(UploadPackError::UnsupportedCommand)?;
                    let hex = arguments
                        .split(u8::is_ascii_whitespace)
                        .next()
                        .ok_or(UploadPackError::MalformedRequest)?;
                    let id = parse_sha1(hex)?;
                    if !advertised_roots.contains(&id) {
                        return Err(UploadPackError::UnauthorizedWant);
                    }
                    if seen_wants.insert(id) {
                        wants.push(id);
                    }
                    if wants.len() > MAX_UPLOAD_PACK_WANTS {
                        return Err(UploadPackError::TooManyWants);
                    }
                }
                PacketLineRef::Flush if !flushed => flushed = true,
                PacketLineRef::Data(line) if flushed && !done && !request_end => {
                    if line == b"done\n" {
                        done = true;
                        continue;
                    }
                    let id = line
                        .strip_prefix(b"have ")
                        .and_then(|value| value.strip_suffix(b"\n"))
                        .ok_or(UploadPackError::UnsupportedCommand)
                        .and_then(parse_sha1)?;
                    haves.insert(id);
                    if haves.len() > MAX_UPLOAD_PACK_HAVES {
                        return Err(UploadPackError::TooManyHaves);
                    }
                }
                PacketLineRef::Flush if flushed && !request_end => request_end = true,
                PacketLineRef::Data(_)
                | PacketLineRef::Flush
                | PacketLineRef::Delimiter
                | PacketLineRef::ResponseEnd => {
                    return Err(UploadPackError::UnsupportedCommand);
                }
            }
        }
        if wants.is_empty() || !flushed || (!done && !request_end) {
            return Err(UploadPackError::MalformedRequest);
        }
        Ok(Self { wants, done })
    }

    /// Returns the authorized roots requested by the client.
    #[must_use]
    pub fn wants(&self) -> &[GitObjectId] {
        &self.wants
    }

    /// Returns whether the client ended negotiation and expects a pack.
    #[must_use]
    pub const fn is_done(&self) -> bool {
        self.done
    }
}

fn decode_gzip(input: &[u8]) -> Result<Vec<u8>, UploadPackError> {
    let maximum = u64::try_from(MAX_UPLOAD_PACK_REQUEST_BYTES).unwrap_or(u64::MAX);
    let mut decoder = GzDecoder::new(input).take(maximum.saturating_add(1));
    let mut output = Vec::new();
    decoder
        .read_to_end(&mut output)
        .map_err(UploadPackError::InvalidCompression)?;
    if output.len() > MAX_UPLOAD_PACK_REQUEST_BYTES {
        return Err(UploadPackError::RequestTooLarge);
    }
    Ok(output)
}

/// Encodes a complete initial response containing `NAK` and one pack v2.
///
/// # Errors
///
/// Rejects invalid identities and input or output beyond fixed bounds.
pub fn encode_initial_response(objects: &[PackObject<'_>]) -> Result<Vec<u8>, UploadPackError> {
    validate_pack_input(objects)?;
    let entries = objects.iter().map(|object| {
        let kind = gix_object_kind(object.kind);
        let data = gix_object::Data {
            kind,
            data: object.body,
            object_hash: gix_hash::Kind::Sha1,
        };
        let count = gix_pack::data::output::Count::from_data(
            gix_hash::ObjectId::from_bytes_or_panic(object.id.as_bytes()),
            None,
        );
        gix_pack::data::output::Entry::from_data(&count, &data, gix_zlib::Compression::DEFAULT)
            .map(|entry| vec![entry])
    });
    let count = u32::try_from(objects.len()).map_err(|_| UploadPackError::PackTooLarge)?;
    let mut encoder = gix_pack::data::output::bytes::FromEntriesIter::new(
        entries,
        BoundedWriter::new(MAX_FETCH_PACK_BYTES),
        count,
        gix_pack::data::Version::V2,
        gix_hash::Kind::Sha1,
    );
    for result in &mut encoder {
        result.map_err(git_error)?;
    }
    let pack = encoder.into_write().bytes;
    let mut response = Vec::with_capacity(pack.len() + 8);
    gix_packetline::blocking_io::encode::data_to_write(b"NAK\n", &mut response)?;
    response.extend_from_slice(&pack);
    Ok(response)
}

/// Encodes a potentially large upload-pack response directly into a writer.
///
/// # Errors
///
/// Rejects an incorrect object count, invalid object identities, objects beyond
/// the import-scale bounds, or an encoded response larger than the byte bound.
pub fn encode_large_response<W, I>(
    writer: W,
    object_count: usize,
    objects: I,
) -> Result<W, UploadPackError>
where
    W: Write,
    I: Iterator<Item = Result<OwnedPackObject, UploadPackError>>,
{
    if object_count == 0 || object_count > MAX_IMPORT_OBJECTS {
        return Err(UploadPackError::PackTooLarge);
    }
    let count = u32::try_from(object_count).map_err(|_| UploadPackError::PackTooLarge)?;
    let mut writer = writer;
    gix_packetline::blocking_io::encode::data_to_write(b"NAK\n", &mut writer)?;
    let mut total_object_bytes = 0_u64;
    let entries = objects.map(move |object| {
        object
            .and_then(|object| owned_pack_entry(&object, &mut total_object_bytes))
            .map_err(|error| gix_error::Exn::from(error).into_error())
            .map(|entry| vec![entry])
    });
    let mut encoder = gix_pack::data::output::bytes::FromEntriesIter::new(
        entries,
        ByteLimitedWriter::new(writer, MAX_LARGE_PACK_RESPONSE_BYTES),
        count,
        gix_pack::data::Version::V2,
        gix_hash::Kind::Sha1,
    );
    let mut encoded_count = 0_usize;
    for result in &mut encoder {
        result.map_err(git_error)?;
        encoded_count = encoded_count
            .checked_add(1)
            .ok_or(UploadPackError::PackTooLarge)?;
    }
    if encoded_count != object_count + 1 {
        return Err(UploadPackError::PackObjectCountMismatch);
    }
    Ok(encoder.into_write().into_inner())
}

fn owned_pack_entry(
    object: &OwnedPackObject,
    total_object_bytes: &mut u64,
) -> Result<gix_pack::data::output::Entry, UploadPackError> {
    let length = u64::try_from(object.body.len()).unwrap_or(u64::MAX);
    *total_object_bytes = total_object_bytes
        .checked_add(length)
        .ok_or(UploadPackError::PackTooLarge)?;
    if length > MAX_GIT_OBJECT_BYTES || *total_object_bytes > MAX_IMPORT_BYTES {
        return Err(UploadPackError::PackTooLarge);
    }
    let kind = gix_object_kind(object.kind);
    let data = gix_object::Data {
        kind,
        data: &object.body,
        object_hash: gix_hash::Kind::Sha1,
    };
    let actual =
        gix_object::compute_hash(gix_hash::Kind::Sha1, kind, &object.body).map_err(git_error)?;
    if actual.as_slice() != object.id.as_bytes() {
        return Err(UploadPackError::ObjectIdMismatch);
    }
    let count = gix_pack::data::output::Count::from_data(
        gix_hash::ObjectId::from_bytes_or_panic(object.id.as_bytes()),
        None,
    );
    gix_pack::data::output::Entry::from_data(&count, &data, gix_zlib::Compression::DEFAULT)
        .map_err(git_error)
}

fn validate_pack_input(objects: &[PackObject<'_>]) -> Result<(), UploadPackError> {
    if objects.len() > MAX_SEGMENT_OBJECTS {
        return Err(UploadPackError::PackTooLarge);
    }
    let mut total = 0_u64;
    for object in objects {
        let length = u64::try_from(object.body.len()).unwrap_or(u64::MAX);
        total = total
            .checked_add(length)
            .ok_or(UploadPackError::PackTooLarge)?;
        if length > MAX_GIT_OBJECT_BYTES || total > MAX_SEGMENT_BYTES {
            return Err(UploadPackError::PackTooLarge);
        }
        let actual = gix_object::compute_hash(
            gix_hash::Kind::Sha1,
            gix_object_kind(object.kind),
            object.body,
        )
        .map_err(git_error)?;
        if actual.as_slice() != object.id.as_bytes() {
            return Err(UploadPackError::ObjectIdMismatch);
        }
    }
    Ok(())
}

pub(super) fn parse_sha1(hex: &[u8]) -> Result<GitObjectId, UploadPackError> {
    if hex.len() != 40 {
        return Err(UploadPackError::MalformedRequest);
    }
    let mut bytes = [0_u8; 20];
    for (output, pair) in bytes.iter_mut().zip(hex.chunks_exact(2)) {
        *output = (hex_nibble(pair[0])? << 4) | hex_nibble(pair[1])?;
    }
    Ok(GitObjectId::from_sha1(bytes))
}

const fn hex_nibble(byte: u8) -> Result<u8, UploadPackError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        _ => Err(UploadPackError::MalformedRequest),
    }
}

fn git_error(error: impl std::fmt::Display) -> UploadPackError {
    UploadPackError::Git(error.to_string())
}

struct BoundedWriter {
    bytes: Vec<u8>,
    maximum: usize,
}

struct ByteLimitedWriter<W> {
    inner: W,
    written: u64,
    maximum: u64,
}

impl<W> ByteLimitedWriter<W> {
    const fn new(inner: W, maximum: u64) -> Self {
        Self {
            inner,
            written: 0,
            maximum,
        }
    }

    fn into_inner(self) -> W {
        self.inner
    }
}

impl<W: Write> Write for ByteLimitedWriter<W> {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        let length = u64::try_from(buffer.len()).unwrap_or(u64::MAX);
        if length > self.maximum.saturating_sub(self.written) {
            return Err(std::io::Error::other("encoded Git pack exceeds its bound"));
        }
        let written = self.inner.write(buffer)?;
        self.written = self
            .written
            .saturating_add(u64::try_from(written).unwrap_or(u64::MAX));
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl BoundedWriter {
    const fn new(maximum: usize) -> Self {
        Self {
            bytes: Vec::new(),
            maximum,
        }
    }
}

impl Write for BoundedWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        if buffer.len() > self.maximum.saturating_sub(self.bytes.len()) {
            return Err(std::io::Error::other("encoded Git pack exceeds its bound"));
        }
        self.bytes.extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Initial upload-pack parsing or encoding failure.
#[derive(Debug, thiserror::Error)]
pub enum UploadPackError {
    /// Request bytes exceeded the fixed HTTP and parser bound.
    #[error("upload-pack request exceeds its byte bound")]
    RequestTooLarge,
    /// The smart-HTTP body used a content encoding Forge does not accept.
    #[error("upload-pack request uses an unsupported content encoding")]
    UnsupportedContentEncoding,
    /// The smart-HTTP gzip body was invalid.
    #[error("invalid compressed upload-pack request: {0}")]
    InvalidCompression(#[source] std::io::Error),
    /// Packet lines did not form a complete initial negotiation.
    #[error("malformed upload-pack request")]
    MalformedRequest,
    /// The client requested negotiation behavior not yet supported.
    #[error("unsupported upload-pack command")]
    UnsupportedCommand,
    /// A wanted object was not an advertised ref target.
    #[error("wanted object is not an advertised root")]
    UnauthorizedWant,
    /// The request contained too many distinct wants.
    #[error("upload-pack request exceeds its want bound")]
    TooManyWants,
    /// The request contained too many distinct haves.
    #[error("upload-pack request exceeds its have bound")]
    TooManyHaves,
    /// Pack inputs or encoded bytes exceeded a fixed bound.
    #[error("fetch pack exceeds its bound")]
    PackTooLarge,
    /// The object iterator did not yield its declared number of objects.
    #[error("fetch pack object count does not match its declaration")]
    PackObjectCountMismatch,
    /// A supplied body did not hash to its claimed object ID.
    #[error("pack object identity mismatch")]
    ObjectIdMismatch,
    /// A Git protocol library rejected the operation.
    #[error("Git protocol operation failed: {0}")]
    Git(String),
    /// Packet-line response encoding failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[cfg(test)]
mod tests {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };

    use flate2::{Compression, write::GzEncoder};

    use super::*;

    #[test]
    fn initial_request_requires_an_advertised_want_flush_and_done()
    -> Result<(), Box<dyn std::error::Error>> {
        let id = GitObjectId::from_sha1([1; 20]);
        let roots = BTreeSet::from([id]);
        let complete = request(id, true)?;
        assert_eq!(UploadPackRequest::parse(&complete, &roots)?.wants(), &[id]);

        let incomplete = request(id, false)?;
        assert!(matches!(
            UploadPackRequest::parse(&incomplete, &roots),
            Err(UploadPackError::MalformedRequest)
        ));
        assert!(matches!(
            UploadPackRequest::parse(&complete, &BTreeSet::new()),
            Err(UploadPackError::UnauthorizedWant)
        ));
        assert!(matches!(
            UploadPackRequest::parse(
                &vec![0; MAX_UPLOAD_PACK_REQUEST_BYTES + 1],
                &BTreeSet::new()
            ),
            Err(UploadPackError::RequestTooLarge)
        ));
        Ok(())
    }

    #[test]
    fn gzip_request_decodes_within_the_upload_pack_bound() -> Result<(), Box<dyn std::error::Error>>
    {
        let id = GitObjectId::from_sha1([1; 20]);
        let roots = BTreeSet::from([id]);
        let request = request(id, true)?;

        assert_eq!(
            UploadPackRequest::parse_http(&gzip(&request)?, Some("gzip"), &roots)?.wants(),
            &[id]
        );
        Ok(())
    }

    #[test]
    fn gzip_request_is_rejected_when_decoded_bytes_exceed_the_bound()
    -> Result<(), Box<dyn std::error::Error>> {
        let input = gzip(&vec![0; MAX_UPLOAD_PACK_REQUEST_BYTES + 1])?;

        assert!(matches!(
            UploadPackRequest::parse_http(&input, Some("gzip"), &BTreeSet::new()),
            Err(UploadPackError::RequestTooLarge)
        ));
        Ok(())
    }

    #[test]
    fn incremental_request_accepts_bounded_haves_and_one_request_end_flush()
    -> Result<(), Box<dyn std::error::Error>> {
        let want = GitObjectId::from_sha1([1; 20]);
        let roots = BTreeSet::from([want]);
        let mut request = request_with_haves(want, MAX_UPLOAD_PACK_HAVES, true)?;

        assert_eq!(UploadPackRequest::parse(&request, &roots)?.wants(), &[want]);
        assert!(matches!(
            UploadPackRequest::parse(
                &request_with_haves(want, MAX_UPLOAD_PACK_HAVES + 1, true)?,
                &roots,
            ),
            Err(UploadPackError::TooManyHaves)
        ));

        gix_packetline::blocking_io::encode::flush_to_write(&mut request)?;
        assert!(matches!(
            UploadPackRequest::parse(&request, &roots),
            Err(UploadPackError::UnsupportedCommand)
        ));
        Ok(())
    }

    #[test]
    fn incremental_negotiation_round_ends_at_the_second_flush()
    -> Result<(), Box<dyn std::error::Error>> {
        let want = GitObjectId::from_sha1([1; 20]);
        let roots = BTreeSet::from([want]);
        let request = request_with_haves(want, 16, false)?;

        assert!(!UploadPackRequest::parse(&request, &roots)?.is_done());
        Ok(())
    }

    #[test]
    fn initial_request_accepts_every_repository_ref_as_a_distinct_want()
    -> Result<(), Box<dyn std::error::Error>> {
        let count = MAX_UPLOAD_PACK_WANTS;
        let roots = (0..count)
            .map(|index| {
                let mut bytes = [0_u8; 20];
                bytes[12..]
                    .copy_from_slice(&u64::try_from(index).unwrap_or(u64::MAX).to_be_bytes());
                GitObjectId::from_sha1(bytes)
            })
            .collect::<BTreeSet<_>>();
        let mut request = Vec::new();
        for root in &roots {
            gix_packetline::blocking_io::encode::data_to_write(
                format!("want {root}\n").as_bytes(),
                &mut request,
            )?;
        }
        gix_packetline::blocking_io::encode::flush_to_write(&mut request)?;
        gix_packetline::blocking_io::encode::data_to_write(b"done\n", &mut request)?;

        assert_eq!(
            UploadPackRequest::parse(&request, &roots)?.wants().len(),
            count
        );
        Ok(())
    }

    #[test]
    fn pack_input_identity_is_verified() {
        let object = PackObject::new(
            GitObjectId::from_sha1([0; 20]),
            GitObjectKind::Blob,
            b"content",
        );
        assert!(matches!(
            encode_initial_response(&[object]),
            Err(UploadPackError::ObjectIdMismatch)
        ));
    }

    #[test]
    fn real_git_indexes_a_successful_pack_response() -> Result<(), Box<dyn std::error::Error>> {
        let body = b"hello from Forge\n";
        let hash = gix_object::compute_hash(gix_hash::Kind::Sha1, gix_object::Kind::Blob, body)?;
        let id = GitObjectId::from_sha1(hash.as_slice().try_into()?);
        let response = encode_initial_response(&[PackObject::new(id, GitObjectKind::Blob, body)])?;
        let pack = response
            .strip_prefix(b"0008NAK\n")
            .ok_or_else(|| std::io::Error::other("upload-pack response omitted NAK"))?;
        let repository = tempfile::tempdir()?;
        let initialized = Command::new("git")
            .args(["init", "--bare", "--quiet"])
            .arg(repository.path())
            .status()?;
        if !initialized.success() {
            return Err(std::io::Error::other("git init failed").into());
        }
        let mut child = Command::new("git")
            .arg("-C")
            .arg(repository.path())
            .args(["index-pack", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .ok_or_else(|| std::io::Error::other("git index-pack stdin was absent"))?
            .write_all(pack)?;
        let output = child.wait_with_output()?;
        if !output.status.success() {
            return Err(std::io::Error::other(format!(
                "git index-pack rejected Forge pack: {}",
                String::from_utf8_lossy(&output.stderr)
            ))
            .into());
        }
        Ok(())
    }

    #[test]
    fn large_response_exceeds_one_segment_without_buffering_the_pack()
    -> Result<(), Box<dyn std::error::Error>> {
        let body = Vec::new();
        let hash = gix_object::compute_hash(gix_hash::Kind::Sha1, gix_object::Kind::Blob, &body)?;
        let id = GitObjectId::from_sha1(hash.as_slice().try_into()?);
        let count = MAX_SEGMENT_OBJECTS + 1;
        let objects = std::iter::repeat_with(move || {
            Ok(OwnedPackObject::new(id, GitObjectKind::Blob, Vec::new()))
        })
        .take(count);

        encode_large_response(std::io::sink(), count, objects)?;
        Ok(())
    }

    fn request(id: GitObjectId, done: bool) -> Result<Vec<u8>, std::io::Error> {
        let mut request = Vec::new();
        gix_packetline::blocking_io::encode::data_to_write(
            format!("want {id} agent=git/2.0\n").as_bytes(),
            &mut request,
        )?;
        gix_packetline::blocking_io::encode::flush_to_write(&mut request)?;
        if done {
            gix_packetline::blocking_io::encode::data_to_write(b"done\n", &mut request)?;
        }
        Ok(request)
    }

    fn gzip(body: &[u8]) -> Result<Vec<u8>, std::io::Error> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(body)?;
        encoder.finish()
    }

    fn request_with_haves(
        want: GitObjectId,
        have_count: usize,
        done: bool,
    ) -> Result<Vec<u8>, std::io::Error> {
        let mut request = request(want, false)?;
        for index in 0..have_count {
            let mut bytes = [0_u8; 20];
            bytes[12..].copy_from_slice(&u64::try_from(index).unwrap_or(u64::MAX).to_be_bytes());
            gix_packetline::blocking_io::encode::data_to_write(
                format!("have {}\n", GitObjectId::from_sha1(bytes)).as_bytes(),
                &mut request,
            )?;
        }
        if done {
            gix_packetline::blocking_io::encode::data_to_write(b"done\n", &mut request)?;
        }
        gix_packetline::blocking_io::encode::flush_to_write(&mut request)?;
        Ok(request)
    }
}
