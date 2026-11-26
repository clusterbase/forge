//! Git protocol encoding owned by Forge.

mod pack_decode;
mod receive_pack;
mod upload_pack;

pub use pack_decode::{PackDecodeError, ReceivedObject, decode_receive_pack};

pub use receive_pack::{
    MAX_RECEIVE_COMMANDS, MAX_RECEIVE_PACK_REQUEST_BYTES, ReceiveCommand, ReceivePackError,
    ReceivePackRequest, receive_pack_atomic_rejection, receive_pack_protected_ref_rejection,
    receive_pack_success,
};

pub use upload_pack::{
    MAX_UPLOAD_PACK_REQUEST_BYTES, OwnedPackObject, PackObject, UPLOAD_PACK_NEGOTIATION_RESPONSE,
    UploadPackError, UploadPackRequest, encode_initial_response, encode_large_response,
};

use forge_core::{GitObjectId, GitObjectKind, GitRefName, MAX_REPOSITORY_REFS};
use gix_packetline::blocking_io::encode::{data_to_write, flush_to_write};

/// Maximum number of refs encoded in one smart-HTTP advertisement.
const MAX_ADVERTISED_REFS: usize = MAX_REPOSITORY_REFS;
const UPLOAD_CAPABILITIES: &str = concat!(
    "\0object-format=sha1 agent=forge/",
    env!("CARGO_PKG_VERSION")
);
const RECEIVE_CAPABILITIES: &str = concat!(
    "\0report-status atomic delete-refs object-format=sha1 agent=forge/",
    env!("CARGO_PKG_VERSION")
);

const fn gix_object_kind(kind: GitObjectKind) -> gix_object::Kind {
    match kind {
        GitObjectKind::Blob => gix_object::Kind::Blob,
        GitObjectKind::Tree => gix_object::Kind::Tree,
        GitObjectKind::Commit => gix_object::Kind::Commit,
        GitObjectKind::Tag => gix_object::Kind::Tag,
    }
}

/// One repository ref exposed during Git service discovery.
#[derive(Clone, Copy)]
pub struct AdvertisedRef<'a> {
    object_id: GitObjectId,
    name: &'a GitRefName,
}

impl<'a> AdvertisedRef<'a> {
    /// Creates one advertised ref from validated domain values.
    #[must_use]
    pub const fn new(object_id: GitObjectId, name: &'a GitRefName) -> Self {
        Self { object_id, name }
    }
}

/// Encodes smart-HTTP upload-pack discovery.
///
/// # Errors
///
/// Returns an I/O error when a ref cannot be packet-line encoded.
pub fn upload_pack_advertisement(
    head: Option<AdvertisedRef<'_>>,
    refs: &[AdvertisedRef<'_>],
) -> Result<Vec<u8>, std::io::Error> {
    advertisement("git-upload-pack", head, refs, UPLOAD_CAPABILITIES)
}

/// Encodes smart-HTTP receive-pack discovery.
///
/// # Errors
///
/// Returns an I/O error when a ref cannot be packet-line encoded.
pub fn receive_pack_advertisement(refs: &[AdvertisedRef<'_>]) -> Result<Vec<u8>, std::io::Error> {
    advertisement("git-receive-pack", None, refs, RECEIVE_CAPABILITIES)
}

fn advertisement(
    service: &str,
    head: Option<AdvertisedRef<'_>>,
    refs: &[AdvertisedRef<'_>],
    capabilities: &str,
) -> Result<Vec<u8>, std::io::Error> {
    if refs.len() > MAX_ADVERTISED_REFS {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Git ref advertisement exceeds the fixed ref-count bound",
        ));
    }

    let mut output = Vec::new();
    data_to_write(format!("# service={service}\n").as_bytes(), &mut output)?;
    flush_to_write(&mut output)?;

    if refs.is_empty() {
        data_to_write(
            format!("0000000000000000000000000000000000000000 capabilities^{{}}{capabilities}\n")
                .as_bytes(),
            &mut output,
        )?;
    } else {
        let mut sorted = refs.to_vec();
        sorted.sort_unstable_by(|left, right| left.name.as_str().cmp(right.name.as_str()));
        if let Some(head) = head {
            data_to_write(
                format!(
                    "{} HEAD{capabilities} symref=HEAD:{}\n",
                    head.object_id,
                    head.name.as_str()
                )
                .as_bytes(),
                &mut output,
            )?;
        }
        for (index, reference) in sorted.iter().enumerate() {
            let reference_capabilities = if head.is_none() && index == 0 {
                capabilities
            } else {
                ""
            };
            data_to_write(
                format!(
                    "{} {}{reference_capabilities}\n",
                    reference.object_id,
                    reference.name.as_str()
                )
                .as_bytes(),
                &mut output,
            )?;
        }
    }
    flush_to_write(&mut output)?;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_repository_advertises_capabilities_without_a_ref() -> Result<(), std::io::Error> {
        let advertisement = upload_pack_advertisement(None, &[])?;

        assert!(
            advertisement
                .windows(15)
                .any(|part| part == b"capabilities^{}")
        );
        Ok(())
    }

    #[test]
    fn refs_are_sorted_and_capabilities_appear_once() -> Result<(), Box<dyn std::error::Error>> {
        let first = GitRefName::new("refs/heads/z-last".to_owned())?;
        let second = GitRefName::new("refs/heads/a-first".to_owned())?;
        let refs = [
            AdvertisedRef::new(GitObjectId::from_sha1([1; 20]), &first),
            AdvertisedRef::new(GitObjectId::from_sha1([2; 20]), &second),
        ];
        let advertisement = upload_pack_advertisement(Some(refs[1]), &refs)?;
        let first_position = find(
            &advertisement,
            format!("{} refs/heads/a-first", refs[1].object_id).as_bytes(),
        )?;
        let last_position = find(
            &advertisement,
            format!("{} refs/heads/z-last", refs[0].object_id).as_bytes(),
        )?;
        let capability_count = advertisement
            .windows(UPLOAD_CAPABILITIES.len())
            .filter(|part| *part == UPLOAD_CAPABILITIES.as_bytes())
            .count();

        assert!(first_position < last_position);
        assert_eq!(capability_count, 1);
        assert!(find(&advertisement, b" HEAD").is_ok());
        assert!(find(&advertisement, b"symref=HEAD:refs/heads/a-first").is_ok());
        Ok(())
    }

    #[test]
    fn unborn_default_ref_still_advertises_existing_refs() -> Result<(), Box<dyn std::error::Error>>
    {
        let reference = GitRefName::new("refs/heads/feature".to_owned())?;
        let object_id = GitObjectId::from_sha1([3; 20]);

        let advertisement =
            upload_pack_advertisement(None, &[AdvertisedRef::new(object_id, &reference)])?;

        assert!(
            find(
                &advertisement,
                format!("{object_id} refs/heads/feature").as_bytes()
            )
            .is_ok()
        );
        assert!(find(&advertisement, b" HEAD").is_err());
        assert_eq!(
            advertisement
                .windows(UPLOAD_CAPABILITIES.len())
                .filter(|part| *part == UPLOAD_CAPABILITIES.as_bytes())
                .count(),
            1
        );
        Ok(())
    }

    #[test]
    fn ref_count_is_bounded_before_encoding() -> Result<(), Box<dyn std::error::Error>> {
        let name = GitRefName::new("refs/heads/main".to_owned())?;
        let reference = AdvertisedRef::new(GitObjectId::from_sha1([1; 20]), &name);
        let refs = vec![reference; MAX_ADVERTISED_REFS + 1];

        let error = upload_pack_advertisement(Some(reference), &refs)
            .err()
            .ok_or_else(|| {
                std::io::Error::other("oversized ref advertisement unexpectedly succeeded")
            })?;

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        Ok(())
    }

    #[test]
    fn receive_pack_advertises_sorted_refs_without_head() -> Result<(), Box<dyn std::error::Error>>
    {
        let later = GitRefName::new("refs/heads/z-last".to_owned())?;
        let earlier = GitRefName::new("refs/heads/a-first".to_owned())?;
        let refs = [
            AdvertisedRef::new(GitObjectId::from_sha1([1; 20]), &later),
            AdvertisedRef::new(GitObjectId::from_sha1([2; 20]), &earlier),
        ];

        let advertisement = receive_pack_advertisement(&refs)?;

        assert!(find(&advertisement, b"# service=git-receive-pack").is_ok());
        assert!(find(&advertisement, b"report-status").is_ok());
        assert!(find(&advertisement, b"atomic").is_ok());
        assert!(find(&advertisement, b"delete-refs").is_ok());
        assert!(find(&advertisement, b" HEAD").is_err());
        assert!(
            find(&advertisement, b"refs/heads/a-first")?
                < find(&advertisement, b"refs/heads/z-last")?
        );
        Ok(())
    }

    fn find(haystack: &[u8], needle: &[u8]) -> Result<usize, std::io::Error> {
        haystack
            .windows(needle.len())
            .position(|part| part == needle)
            .ok_or_else(|| std::io::Error::other("packet-line content was absent"))
    }
}
