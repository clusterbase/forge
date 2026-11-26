//! Public, throwaway test keys generated solely for Forge's authentication tests.
use std::time::{SystemTime, UNIX_EPOCH};

use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde_json::json;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

pub(crate) const TEST_AUDIENCE: &str = "forge-test-api";
pub(crate) const TEST_CLIENT_ID: &str = "forge-test-cli";
pub(crate) const UNREACHABLE_ISSUER: &str = "http://127.0.0.1:1";

pub(crate) struct TokenOptions<'a> {
    issuer: &'a str,
    subject: &'a str,
    pub(crate) aud: Option<&'a str>,
    pub(crate) ttl_secs: u64,
}

impl<'a> TokenOptions<'a> {
    pub(crate) const fn defaults(issuer: &'a str, subject: &'a str) -> Self {
        Self {
            issuer,
            subject,
            aud: Some(TEST_AUDIENCE),
            ttl_secs: 3600,
        }
    }
}

pub(crate) fn mint(
    options: &TokenOptions<'_>,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    sign(
        &json!({"iss":options.issuer,"sub":options.subject,"aud":options.aud,
        "iat":now,"exp":now + options.ttl_secs,"client_id":TEST_CLIENT_ID,"scope":"openid profile"}),
        false,
    )
}

pub(crate) fn sign(
    claims: &serde_json::Value,
    rotated: bool,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let (kid, pem) = if rotated {
        (
            "forge-test-rotated",
            include_bytes!("../fixtures/access-token-rotated.pem").as_slice(),
        )
    } else {
        (
            "forge-test",
            include_bytes!("../fixtures/access-token.pem").as_slice(),
        )
    };
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some(kid.to_owned());
    Ok(encode(&header, claims, &EncodingKey::from_rsa_pem(pem)?)?)
}

pub(crate) async fn jwks_server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(path("/.well-known/jwks.json"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(include_str!("../fixtures/jwks.json"), "application/json"),
        )
        .mount(&server)
        .await;
    server
}
