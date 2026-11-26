use prost::Message;
use prost_types::FileDescriptorSet;
use std::error::Error;

pub(super) fn descriptor() -> Result<FileDescriptorSet, Box<dyn Error>> {
    Ok(FileDescriptorSet::decode(
        forge_protocol::FILE_DESCRIPTOR_SET,
    )?)
}
