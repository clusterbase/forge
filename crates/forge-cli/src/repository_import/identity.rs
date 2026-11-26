use forge_core::{GitRefName, RepositoryName};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{ObjectSpec, SourceRef, kind_name};
use crate::server_url::ForgeServerOrigin;

pub(super) fn snapshot_checksum(
    default_ref: &GitRefName,
    refs: &[SourceRef],
    objects: &[ObjectSpec],
) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(b"forge-import-v1\0sha1\0");
    digest.update(default_ref.as_str().as_bytes());
    digest.update([0]);
    for reference in refs {
        digest.update(reference.name.as_str().as_bytes());
        digest.update([0]);
        digest.update(reference.object_id.as_bytes());
    }
    for object in objects {
        digest.update(object.id.as_bytes());
        digest.update(kind_name(object.kind).as_bytes());
        digest.update(object.size.to_be_bytes());
    }
    digest.finalize().into()
}

pub(super) fn ref_page_checksum(refs: &[SourceRef]) -> [u8; 32] {
    let mut digest = Sha256::new();
    for reference in refs {
        let name = reference.name.as_str().as_bytes();
        digest.update(u32::try_from(name.len()).unwrap_or(u32::MAX).to_be_bytes());
        digest.update(name);
        digest.update(reference.object_id.as_bytes());
    }
    digest.finalize().into()
}

pub(super) fn repository_creation_uuid(
    server: &ForgeServerOrigin,
    name: &RepositoryName,
    default_branch: &str,
) -> Uuid {
    let mut digest = Sha256::new();
    digest.update(b"forge-repository-import-create\0");
    update_identity_field(&mut digest, server.as_str().as_bytes());
    update_identity_field(&mut digest, name.as_str().as_bytes());
    update_identity_field(&mut digest, default_branch.as_bytes());
    uuid_from_digest(&digest.finalize())
}

pub(super) fn import_attempt_uuid(
    server: &ForgeServerOrigin,
    repository_id: Uuid,
    snapshot: &[u8; 32],
    restart: u32,
) -> Uuid {
    let digest = Sha256::new()
        .chain_update(b"forge-repository-import-attempt\0")
        .chain_update(server.as_str().as_bytes())
        .chain_update(repository_id.as_bytes())
        .chain_update(snapshot)
        .chain_update(restart.to_be_bytes())
        .finalize();
    uuid_from_digest(&digest)
}

fn update_identity_field(digest: &mut Sha256, field: &[u8]) {
    digest.update(u64::try_from(field.len()).unwrap_or(u64::MAX).to_be_bytes());
    digest.update(field);
}

fn uuid_from_digest(digest: &[u8]) -> Uuid {
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}
