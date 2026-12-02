//! Generated forge contract. Forge owns its semantics.

#[allow(clippy::all, reason = "generated tonic/prost bindings")]
#[rustfmt::skip]
pub mod v1 {
    include!("generated/forge.v1.rs");
}

/// Encoded schema for reflection and contract verification.
pub const FILE_DESCRIPTOR_SET: &[u8] = include_bytes!("generated/forge.binpb");

/// Failed-precondition message for a verified user without a Forge actor.
pub const HANDLE_REQUIRED: &str = "Sign in to Forge and claim a handle before continuing";
