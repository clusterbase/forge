use serde as _;
#[expect(
    dead_code,
    reason = "shared token fixtures serve separate integration tests"
)]
pub(crate) mod token;

#[expect(
    dead_code,
    reason = "shared PostgreSQL harness exposes scenarios used by separate integration tests"
)]
#[path = "../../../forge-postgres/tests/support/mod.rs"]
mod postgres;

use std::sync::Arc;

use forge_objects::{ImmutableObjectStore, ObjectStoreConfig};

pub(crate) use postgres::TestDatabase;

pub(crate) fn control_authenticator(
    issuer: &str,
    audience: &str,
) -> Result<forge_server::ControlAuthenticator, forge_server::access_token::AuthError> {
    forge_server::access_token::AccessTokenVerifier::new(
        issuer,
        audience,
        &format!("{issuer}/.well-known/jwks.json"),
    )
    .map(forge_server::ControlAuthenticator::new)
}

pub(crate) fn unused_authority()
-> Result<Arc<ImmutableObjectStore>, forge_objects::ObjectStoreError> {
    ImmutableObjectStore::new(ObjectStoreConfig::s3(
        "http://127.0.0.1:1",
        "unused",
        "auto",
        "unused",
        "unused",
    ))
    .map(Arc::new)
}
