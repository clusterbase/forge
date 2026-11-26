//! Ownership relocation must not change any RPC or message wire identity.
use prost::Message;
use prost_types::FileDescriptorSet;

fn normalized(bytes: &[u8]) -> Result<FileDescriptorSet, prost::DecodeError> {
    let mut set = FileDescriptorSet::decode(bytes)?;
    for file in &mut set.file {
        file.source_code_info = None;
        if let Some(options) = &mut file.options {
            options.go_package = None;
            if *options == Default::default() {
                file.options = None;
            }
        }
    }
    set.file.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(set)
}

#[test]
fn moving_ownership_preserves_wire_contract_without_go_distribution_metadata()
-> Result<(), prost::DecodeError> {
    assert_eq!(
        normalized(include_bytes!("fixtures/before-move.binpb"))?,
        normalized(forge_protocol::FILE_DESCRIPTOR_SET)?
    );
    Ok(())
}
