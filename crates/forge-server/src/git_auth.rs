//! Smart-HTTP Git credential authentication.

use axum::{
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse as _, Response},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use sha2::{Digest as _, Sha256};

const MAX_CREDENTIAL_BYTES: usize = 256;

pub(super) fn credential_digest(headers: &HeaderMap) -> Option<[u8; 32]> {
    let authorization = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, encoded) = authorization.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") || encoded.len() > MAX_CREDENTIAL_BYTES * 2 {
        return None;
    }
    let decoded = STANDARD.decode(encoded).ok()?;
    let separator = decoded.iter().position(|byte| *byte == b':')?;
    let (username, token_with_separator) = decoded.split_at(separator);
    let token = token_with_separator.get(1..)?;
    if username != b"forge"
        || token.is_empty()
        || token.len() > MAX_CREDENTIAL_BYTES
        || token.contains(&b' ')
    {
        return None;
    }
    Some(Sha256::digest(token).into())
}

pub(super) fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Basic realm=\"forge\"")],
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::*;

    #[test]
    fn basic_authentication_hashes_only_the_opaque_password() -> Result<(), Box<dyn Error>> {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Basic {}", STANDARD.encode("forge:repository-secret")).parse()?,
        );
        assert_eq!(
            credential_digest(&headers),
            Some(Sha256::digest(b"repository-secret").into())
        );
        Ok(())
    }
}
