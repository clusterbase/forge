//! Generate Rust bindings from the descriptor compiled by the pinned Buf tool.
use prost::Message;
use std::{error::Error, fs, path::PathBuf};

fn main() -> Result<(), Box<dyn Error>> {
    let output = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .ok_or("missing output directory")?,
    );
    let bytes = fs::read(output.join("forge.binpb"))?;
    let descriptors = prost_types::FileDescriptorSet::decode(bytes.as_slice())?;
    tonic_prost_build::configure()
        .out_dir(output)
        .emit_rerun_if_changed(false)
        .compile_fds(descriptors)?;
    Ok(())
}
