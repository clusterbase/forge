use std::collections::HashSet;

use forge_core::{GitObjectId, GitRefName, MAX_ATOMIC_REF_UPDATES};
use gix_packetline::{PacketLineRef, decode};

use crate::upload_pack::parse_sha1;

/// Maximum accepted bytes in one protocol-v0 receive-pack request.
pub const MAX_RECEIVE_PACK_REQUEST_BYTES: usize = 65 * 1024 * 1024;
/// Maximum ref updates accepted in one atomic receive-pack request.
pub const MAX_RECEIVE_COMMANDS: usize = MAX_ATOMIC_REF_UPDATES;

/// Encodes a successful report-status response after durable publication.
///
/// # Errors
///
/// Returns an I/O error when the validated ref cannot be packet-line encoded.
pub fn receive_pack_success(names: &[GitRefName]) -> Result<Vec<u8>, std::io::Error> {
    let mut response = Vec::new();
    gix_packetline::blocking_io::encode::data_to_write(b"unpack ok\n", &mut response)?;
    for name in names {
        gix_packetline::blocking_io::encode::data_to_write(
            format!("ok {}\n", name.as_str()).as_bytes(),
            &mut response,
        )?;
    }
    gix_packetline::blocking_io::encode::flush_to_write(&mut response)?;
    Ok(response)
}

/// Encodes an atomic ref-update rejection after the pack was unpacked.
///
/// # Errors
///
/// Returns an I/O error when a validated ref cannot be packet-line encoded.
pub fn receive_pack_atomic_rejection(names: &[GitRefName]) -> Result<Vec<u8>, std::io::Error> {
    receive_pack_rejection(names, "atomic update rejected")
}

/// Encodes an atomic rejection when any update targets a protected ref.
///
/// # Errors
///
/// Returns an I/O error when a validated ref cannot be packet-line encoded.
pub fn receive_pack_protected_ref_rejection(
    names: &[GitRefName],
) -> Result<Vec<u8>, std::io::Error> {
    receive_pack_rejection(names, "protected ref requires a reviewed change")
}

fn receive_pack_rejection(names: &[GitRefName], reason: &str) -> Result<Vec<u8>, std::io::Error> {
    let mut response = Vec::new();
    gix_packetline::blocking_io::encode::data_to_write(b"unpack ok\n", &mut response)?;
    for name in names {
        gix_packetline::blocking_io::encode::data_to_write(
            format!("ng {} {reason}\n", name.as_str()).as_bytes(),
            &mut response,
        )?;
    }
    gix_packetline::blocking_io::encode::flush_to_write(&mut response)?;
    Ok(response)
}

/// One validated ref update from a receive-pack request.
#[derive(Debug, Eq, PartialEq)]
pub struct ReceiveCommand {
    expected: Option<GitObjectId>,
    new: Option<GitObjectId>,
    name: GitRefName,
}

impl ReceiveCommand {
    /// Returns the expected current object, or `None` when creating a ref.
    #[must_use]
    pub const fn expected_object_id(&self) -> Option<GitObjectId> {
        self.expected
    }

    /// Returns the requested new object, or `None` when deleting the ref.
    #[must_use]
    pub const fn new_object_id(&self) -> Option<GitObjectId> {
        self.new
    }

    /// Returns the validated fully qualified ref name.
    #[must_use]
    pub const fn name(&self) -> &GitRefName {
        &self.name
    }
}

/// One bounded protocol-v0 receive-pack command and its raw pack.
pub struct ReceivePackRequest<'a> {
    commands: Vec<ReceiveCommand>,
    pack: &'a [u8],
}

impl<'a> ReceivePackRequest<'a> {
    /// Parses one bounded atomic group of ref updates and its optional pack.
    ///
    /// # Errors
    ///
    /// Rejects oversized, malformed, duplicate, non-atomic, or unsupported requests.
    pub fn parse(input: &'a [u8]) -> Result<Self, ReceivePackError> {
        if input.len() > MAX_RECEIVE_PACK_REQUEST_BYTES {
            return Err(ReceivePackError::RequestTooLarge);
        }
        let (line, mut consumed) = packet(input)?;
        let PacketLineRef::Data(line) = line else {
            return Err(ReceivePackError::MalformedRequest);
        };
        let (first, atomic) = parse_first_command(line)?;
        let mut commands = vec![first];
        let mut names = HashSet::from([commands[0].name.as_str().to_owned()]);
        loop {
            let (line, bytes) = packet(&input[consumed..])?;
            consumed += bytes;
            match line {
                PacketLineRef::Flush => break,
                PacketLineRef::Data(line) => {
                    if commands.len() == MAX_RECEIVE_COMMANDS {
                        return Err(ReceivePackError::TooManyCommands);
                    }
                    let command = parse_followup_command(line)?;
                    if !names.insert(command.name.as_str().to_owned()) {
                        return Err(ReceivePackError::DuplicateRef);
                    }
                    commands.push(command);
                }
                PacketLineRef::Delimiter | PacketLineRef::ResponseEnd => {
                    return Err(ReceivePackError::MalformedRequest);
                }
            }
        }
        if commands.len() > 1 && !atomic {
            return Err(ReceivePackError::AtomicRequired);
        }
        let pack = &input[consumed..];
        if commands.iter().any(|command| command.new.is_some()) {
            if !pack.starts_with(b"PACK") {
                return Err(ReceivePackError::MalformedPack);
            }
        } else if !pack.is_empty() {
            return Err(ReceivePackError::MalformedPack);
        }
        Ok(Self { commands, pack })
    }

    /// Returns the requested ref update.
    #[must_use]
    pub fn commands(&self) -> &[ReceiveCommand] {
        &self.commands
    }

    /// Returns the bounded raw pack bytes for later object validation.
    #[must_use]
    pub const fn pack(&self) -> &'a [u8] {
        self.pack
    }
}

fn packet(input: &[u8]) -> Result<(PacketLineRef<'_>, usize), ReceivePackError> {
    let decode::Stream::Complete {
        line,
        bytes_consumed,
    } = decode::streaming(input).map_err(git_error)?
    else {
        return Err(ReceivePackError::MalformedRequest);
    };
    Ok((line, bytes_consumed))
}

fn parse_first_command(line: &[u8]) -> Result<(ReceiveCommand, bool), ReceivePackError> {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let separator = line
        .iter()
        .position(|byte| *byte == 0)
        .ok_or(ReceivePackError::MalformedRequest)?;
    let (update, capabilities) = line.split_at(separator);
    let capabilities = &capabilities[1..];
    let capabilities = capabilities.strip_prefix(b" ").unwrap_or(capabilities);
    let atomic = validate_capabilities(capabilities)?;
    Ok((parse_update(update)?, atomic))
}

fn parse_followup_command(line: &[u8]) -> Result<ReceiveCommand, ReceivePackError> {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    if line.contains(&0) {
        return Err(ReceivePackError::MalformedRequest);
    }
    parse_update(line)
}

fn parse_update(update: &[u8]) -> Result<ReceiveCommand, ReceivePackError> {
    let mut fields = update.split(|byte| *byte == b' ');
    let expected = parse_sha1(fields.next().ok_or(ReceivePackError::MalformedRequest)?)
        .map_err(|_| ReceivePackError::MalformedRequest)?;
    let new = parse_sha1(fields.next().ok_or(ReceivePackError::MalformedRequest)?)
        .map_err(|_| ReceivePackError::MalformedRequest)?;
    let name = fields.next().ok_or(ReceivePackError::MalformedRequest)?;
    if fields.next().is_some() {
        return Err(ReceivePackError::MalformedRequest);
    }
    let zero = GitObjectId::from_sha1([0; 20]);
    let expected = (expected != zero).then_some(expected);
    let new = (new != zero).then_some(new);
    if expected.is_none() && new.is_none() {
        return Err(ReceivePackError::MalformedRequest);
    }
    let name = std::str::from_utf8(name).map_err(|_| ReceivePackError::MalformedRequest)?;
    if !name.starts_with("refs/") {
        return Err(ReceivePackError::NonCanonicalRef);
    }
    let name = GitRefName::new(name.to_owned()).map_err(ReceivePackError::InvalidRef)?;
    Ok(ReceiveCommand {
        expected,
        new,
        name,
    })
}

fn validate_capabilities(input: &[u8]) -> Result<bool, ReceivePackError> {
    let mut report_status = false;
    let mut object_format = false;
    let mut agent = false;
    let mut atomic = false;
    for capability in input.split(u8::is_ascii_whitespace) {
        match capability {
            b"report-status" if !report_status => report_status = true,
            b"object-format=sha1" if !object_format => object_format = true,
            b"atomic" if !atomic => atomic = true,
            value if value.starts_with(b"agent=") && value.len() > 6 && !agent => agent = true,
            _ => return Err(ReceivePackError::UnsupportedCapability),
        }
    }
    if !report_status {
        return Err(ReceivePackError::UnsupportedCapability);
    }
    Ok(atomic)
}

fn git_error(error: impl std::fmt::Display) -> ReceivePackError {
    ReceivePackError::Git(error.to_string())
}

/// Receive-pack command parsing failure.
#[derive(Debug, thiserror::Error)]
pub enum ReceivePackError {
    /// Request bytes exceeded the fixed bound.
    #[error("receive-pack request exceeds its byte bound")]
    RequestTooLarge,
    /// Packet lines did not form one complete update command.
    #[error("malformed receive-pack request")]
    MalformedRequest,
    /// The request exceeded the fixed ref-update count.
    #[error("receive-pack request has too many ref updates")]
    TooManyCommands,
    /// Multi-ref updates must negotiate Git's atomic capability.
    #[error("multi-ref receive-pack request did not negotiate atomic")]
    AtomicRequired,
    /// One ref appeared more than once in the update group.
    #[error("receive-pack request updates one ref more than once")]
    DuplicateRef,
    /// The client requested a capability Forge did not advertise.
    #[error("unsupported receive-pack capability")]
    UnsupportedCapability,
    /// The update named an invalid Git reference.
    #[error("invalid receive-pack ref: {0}")]
    InvalidRef(forge_core::GitRefNameError),
    /// Pseudorefs such as `HEAD` are not durable repository refs.
    #[error("receive-pack updates must name a ref below refs/")]
    NonCanonicalRef,
    /// The request did not contain a pack after its command section.
    #[error("receive-pack request omitted a Git pack")]
    MalformedPack,
    /// A Git protocol library rejected the request.
    #[error("Git protocol operation failed: {0}")]
    Git(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_one_bounded_create() -> Result<(), Box<dyn std::error::Error>> {
        let new = GitObjectId::from_sha1([1; 20]);
        let request = request(GitObjectId::from_sha1([0; 20]), new, "refs/heads/main")?;

        let parsed = ReceivePackRequest::parse(&request)?;

        assert_eq!(parsed.commands().len(), 1);
        assert_eq!(parsed.commands()[0].expected_object_id(), None);
        assert_eq!(parsed.commands()[0].new_object_id(), Some(new));
        assert_eq!(parsed.commands()[0].name().as_str(), "refs/heads/main");
        assert_eq!(parsed.pack(), b"PACKpayload");
        Ok(())
    }

    #[test]
    fn rejects_non_atomic_duplicate_and_unsupported_updates()
    -> Result<(), Box<dyn std::error::Error>> {
        let old = GitObjectId::from_sha1([1; 20]);
        let new = GitObjectId::from_sha1([2; 20]);
        let update = request(old, new, "refs/heads/main")?;
        assert_eq!(
            ReceivePackRequest::parse(&update)?.commands()[0].expected_object_id(),
            Some(old)
        );
        let mut multiple = request(old, new, "refs/heads/main")?;
        insert_command(&mut multiple, old, new, "refs/heads/mirror")?;
        assert!(matches!(
            ReceivePackRequest::parse(&multiple),
            Err(ReceivePackError::AtomicRequired)
        ));

        let mut duplicate = request_with_capabilities(
            old,
            new,
            "refs/heads/main",
            "report-status atomic object-format=sha1",
        )?;
        insert_command(&mut duplicate, old, new, "refs/heads/main")?;
        assert!(matches!(
            ReceivePackRequest::parse(&duplicate),
            Err(ReceivePackError::DuplicateRef)
        ));

        let unsupported = request_with_capabilities(old, new, "refs/heads/main", "delete-refs")?;
        assert!(matches!(
            ReceivePackRequest::parse(&unsupported),
            Err(ReceivePackError::UnsupportedCapability)
        ));

        let pseudoref = request(old, new, "HEAD")?;
        assert!(matches!(
            ReceivePackRequest::parse(&pseudoref),
            Err(ReceivePackError::NonCanonicalRef)
        ));
        Ok(())
    }

    #[test]
    fn parses_a_delete_without_a_pack() -> Result<(), Box<dyn std::error::Error>> {
        let old = GitObjectId::from_sha1([1; 20]);
        let mut request = request(old, GitObjectId::from_sha1([0; 20]), "refs/heads/topic")?;
        assert!(matches!(
            ReceivePackRequest::parse(&request),
            Err(ReceivePackError::MalformedPack)
        ));
        request.truncate(request.len() - b"PACKpayload".len());

        let parsed = ReceivePackRequest::parse(&request)?;

        assert_eq!(parsed.commands().len(), 1);
        assert_eq!(parsed.commands()[0].expected_object_id(), Some(old));
        assert_eq!(parsed.commands()[0].new_object_id(), None);
        assert_eq!(parsed.commands()[0].name().as_str(), "refs/heads/topic");
        assert!(parsed.pack().is_empty());
        Ok(())
    }

    #[test]
    fn parses_bounded_atomic_updates() -> Result<(), Box<dyn std::error::Error>> {
        let old = GitObjectId::from_sha1([1; 20]);
        let new = GitObjectId::from_sha1([2; 20]);
        let mut request = request_with_capabilities(
            old,
            new,
            "refs/heads/main",
            "report-status atomic object-format=sha1 agent=git/2",
        )?;
        let first_line = packet(&request)?.1;
        let mut second = Vec::new();
        gix_packetline::blocking_io::encode::data_to_write(
            format!("{old} {new} refs/heads/mirror").as_bytes(),
            &mut second,
        )?;
        request.splice(first_line..first_line, second);

        let parsed = ReceivePackRequest::parse(&request)?;

        assert_eq!(parsed.commands().len(), 2);
        assert_eq!(parsed.commands()[1].name().as_str(), "refs/heads/mirror");
        Ok(())
    }

    #[test]
    fn rejects_oversized_requests_and_missing_packs() -> Result<(), Box<dyn std::error::Error>> {
        assert!(matches!(
            ReceivePackRequest::parse(&vec![0; MAX_RECEIVE_PACK_REQUEST_BYTES + 1]),
            Err(ReceivePackError::RequestTooLarge)
        ));

        let old = GitObjectId::from_sha1([1; 20]);
        let new = GitObjectId::from_sha1([2; 20]);
        let mut missing_pack = request(old, new, "refs/heads/main")?;
        missing_pack.truncate(missing_pack.len() - b"PACKpayload".len());
        assert!(matches!(
            ReceivePackRequest::parse(&missing_pack),
            Err(ReceivePackError::MalformedPack)
        ));

        let mut too_many = request_with_capabilities(
            old,
            new,
            "refs/heads/root",
            "report-status atomic object-format=sha1",
        )?;
        for index in 0..MAX_RECEIVE_COMMANDS {
            insert_command(
                &mut too_many,
                old,
                new,
                &format!("refs/heads/branch-{index}"),
            )?;
        }
        assert!(matches!(
            ReceivePackRequest::parse(&too_many),
            Err(ReceivePackError::TooManyCommands)
        ));
        Ok(())
    }

    #[test]
    fn success_is_reported_for_every_published_ref() -> Result<(), Box<dyn std::error::Error>> {
        let name = GitRefName::new("refs/heads/main".to_owned())?;

        let response = receive_pack_success(&[name])?;

        assert_eq!(response, b"000eunpack ok\n0017ok refs/heads/main\n0000");
        Ok(())
    }

    #[test]
    fn atomic_rejection_is_reported_for_every_ref() -> Result<(), Box<dyn std::error::Error>> {
        let main = GitRefName::new("refs/heads/main".to_owned())?;
        let mirror = GitRefName::new("refs/heads/mirror".to_owned())?;

        let response = receive_pack_atomic_rejection(&[main, mirror])?;

        assert_eq!(
            response,
            b"000eunpack ok\n002eng refs/heads/main atomic update rejected\n0030ng refs/heads/mirror atomic update rejected\n0000"
        );
        Ok(())
    }

    #[test]
    fn protected_ref_rejection_explains_the_required_workflow()
    -> Result<(), Box<dyn std::error::Error>> {
        let main = GitRefName::new("refs/heads/main".to_owned())?;

        let response = receive_pack_protected_ref_rejection(&[main])?;

        assert_eq!(
            response,
            b"000eunpack ok\n0040ng refs/heads/main protected ref requires a reviewed change\n0000"
        );
        Ok(())
    }

    fn request(old: GitObjectId, new: GitObjectId, name: &str) -> Result<Vec<u8>, std::io::Error> {
        request_with_capabilities(
            old,
            new,
            name,
            "report-status object-format=sha1 agent=git/2",
        )
    }

    fn request_with_capabilities(
        old: GitObjectId,
        new: GitObjectId,
        name: &str,
        capabilities: &str,
    ) -> Result<Vec<u8>, std::io::Error> {
        let mut request = Vec::new();
        gix_packetline::blocking_io::encode::data_to_write(
            format!("{old} {new} {name}\0 {capabilities}").as_bytes(),
            &mut request,
        )?;
        gix_packetline::blocking_io::encode::flush_to_write(&mut request)?;
        request.extend_from_slice(b"PACKpayload");
        Ok(request)
    }

    fn insert_command(
        request: &mut Vec<u8>,
        old: GitObjectId,
        new: GitObjectId,
        name: &str,
    ) -> Result<(), std::io::Error> {
        let first_line = packet(request).map_err(std::io::Error::other)?.1;
        let mut command = Vec::new();
        gix_packetline::blocking_io::encode::data_to_write(
            format!("{old} {new} {name}").as_bytes(),
            &mut command,
        )?;
        request.splice(first_line..first_line, command);
        Ok(())
    }
}
