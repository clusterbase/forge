use crate::support::token::{TEST_AUDIENCE, TokenOptions, mint};

pub(crate) fn hydra_token(
    issuer: &str,
    subject: &str,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    hydra_token_for_audience(issuer, subject, TEST_AUDIENCE)
}

pub(crate) fn hydra_token_for_audience(
    issuer: &str,
    subject: &str,
    audience: &str,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let mut options = TokenOptions::defaults(issuer, subject);
    options.aud = Some(audience);
    mint(&options)
}
