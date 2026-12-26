//! Bounded access-token verification using public JWT and HTTP libraries.
use std::{sync::Arc, time::Duration};

use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
use serde::Deserialize;
use tokio::{sync::Mutex, time::Instant};

const CACHE_TTL: Duration = Duration::from_hours(1);
const REFRESH_INTERVAL: Duration = Duration::from_secs(30);
const MAX_JWKS_BYTES: usize = 64 * 1024;

/// Authentication failures deliberately exclude credentials and upstream details.
#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    /// Invalid or unacceptable credentials.
    #[error("invalid access token")]
    Rejected,
    /// Key service or verifier configuration is unavailable.
    #[error("access token verification unavailable")]
    Unavailable,
}

/// Verified access-token identity; repository authorization remains separate.
#[derive(Clone, Deserialize)]
pub struct VerifiedIdentity {
    /// Provider subject.
    #[serde(rename = "sub")]
    pub subject: String,
    /// OAuth client identity, when supplied by the provider.
    pub client_id: Option<String>,
    #[serde(rename = "typ")]
    token_type: Option<String>,
    /// Absolute expiry in Unix seconds.
    pub exp: u64,
    #[serde(default)]
    scope: Option<serde_json::Value>,
    #[serde(default)]
    scp: Option<serde_json::Value>,
}

impl VerifiedIdentity {
    /// Normalizes the provider's string or array access-token scopes.
    ///
    /// # Errors
    /// Rejects scope values with an unsupported JSON shape.
    pub fn scopes(&self) -> Result<Vec<&str>, AuthError> {
        match self.scope.as_ref().or(self.scp.as_ref()) {
            None | Some(serde_json::Value::Null) => Ok(Vec::new()),
            Some(serde_json::Value::String(value)) => Ok(value.split_whitespace().collect()),
            Some(serde_json::Value::Array(values)) => values
                .iter()
                .map(|value| value.as_str().ok_or(AuthError::Rejected))
                .collect(),
            Some(_) => Err(AuthError::Rejected),
        }
    }
}

struct Keys {
    set: Option<JwkSet>,
    fetched: Option<Instant>,
    attempted: Option<Instant>,
    failed: bool,
}

/// Validates signed API access tokens against one explicitly configured issuer.
#[derive(Clone)]
pub struct AccessTokenVerifier {
    client: reqwest::Client,
    jwks_url: String,
    validation: Validation,
    keys: Arc<Mutex<Keys>>,
}

fn validate_endpoint(value: &str) -> Result<(), AuthError> {
    let url = url::Url::parse(value).map_err(|_| AuthError::Unavailable)?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.query().is_some()
    {
        return Err(AuthError::Unavailable);
    }
    Ok(())
}

pub(crate) fn canonical_issuer(issuer: &str) -> Result<&str, AuthError> {
    validate_endpoint(issuer)?;
    Ok(issuer.trim_end_matches('/'))
}

impl AccessTokenVerifier {
    /// Creates a verifier with mandatory issuer and API audience validation.
    /// The JWKS endpoint may be internal HTTP for a configured cluster provider.
    ///
    /// # Errors
    /// Rejects empty trust settings, URL credentials, or invalid endpoints.
    pub fn new(issuer: &str, audience: &str, jwks_url: &str) -> Result<Self, AuthError> {
        let canonical = canonical_issuer(issuer)?;
        validate_endpoint(jwks_url)?;
        if audience.trim().is_empty() {
            return Err(AuthError::Unavailable);
        }
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_issuer(&[canonical.to_owned(), format!("{canonical}/")]);
        validation.set_audience(&[audience]);
        validation.set_required_spec_claims(&["iss", "sub", "aud", "exp"]);
        validation.validate_nbf = true;
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| AuthError::Unavailable)?;
        Ok(Self {
            client,
            jwks_url: jwks_url.to_owned(),
            validation,
            keys: Arc::new(Mutex::new(Keys {
                set: None,
                fetched: None,
                attempted: None,
                failed: false,
            })),
        })
    }

    /// Warms the key cache before the first authenticated request.
    ///
    /// # Errors
    /// Returns unavailable when the provider cannot supply a valid bounded key set.
    pub async fn refresh(&self) -> Result<(), AuthError> {
        let mut keys = self.keys.lock().await;
        self.refresh_keys(&mut keys).await?;
        drop(keys);
        Ok(())
    }

    /// Verifies signature, access-token type, registered claims and bounded identity.
    ///
    /// # Errors
    /// Distinguishes rejected tokens from unavailable key discovery.
    pub async fn verify(&self, token: &str) -> Result<VerifiedIdentity, AuthError> {
        if token.len() > 8192 {
            return Err(AuthError::Rejected);
        }
        let header = decode_header(token).map_err(|_| AuthError::Rejected)?;
        if header.alg != Algorithm::RS256
            || !header.typ.as_deref().is_some_and(|typ| {
                typ.eq_ignore_ascii_case("JWT") || typ.eq_ignore_ascii_case("at+jwt")
            })
        {
            return Err(AuthError::Rejected);
        }
        let kid = header
            .kid
            .filter(|kid| !kid.is_empty() && kid.len() <= 256)
            .ok_or(AuthError::Rejected)?;
        let key = self.key(&kid).await?;
        let identity = decode::<VerifiedIdentity>(token, &key, &self.validation)
            .map_err(|_| AuthError::Rejected)?
            .claims;
        if identity
            .token_type
            .as_deref()
            .is_some_and(|typ| typ != "Bearer")
            || identity.subject.is_empty()
            || identity.subject.len() > 255
        {
            return Err(AuthError::Rejected);
        }
        identity.scopes()?;
        Ok(identity)
    }

    async fn key(&self, kid: &str) -> Result<DecodingKey, AuthError> {
        let mut keys = self.keys.lock().await;
        let fresh = keys.fetched.is_some_and(|at| at.elapsed() < CACHE_TTL);
        if fresh && let Some(key) = keys.set.as_ref().and_then(|set| set.find(kid)) {
            return DecodingKey::from_jwk(key).map_err(|_| AuthError::Rejected);
        }
        if keys
            .attempted
            .is_some_and(|at| at.elapsed() < REFRESH_INTERVAL)
        {
            return Err(if keys.failed || !fresh {
                AuthError::Unavailable
            } else {
                AuthError::Rejected
            });
        }
        self.refresh_keys(&mut keys).await?;
        let key = keys
            .set
            .as_ref()
            .and_then(|set| set.find(kid))
            .ok_or(AuthError::Rejected)?;
        let decoded = DecodingKey::from_jwk(key).map_err(|_| AuthError::Rejected);
        drop(keys);
        decoded
    }

    async fn refresh_keys(&self, keys: &mut Keys) -> Result<(), AuthError> {
        keys.attempted = Some(Instant::now());
        // Mark failure before awaiting: cancellation must not turn an outage into a rejection.
        keys.failed = true;
        let set = self.fetch_keys().await?;
        keys.set = Some(set);
        keys.fetched = Some(Instant::now());
        keys.failed = false;
        Ok(())
    }

    async fn fetch_keys(&self) -> Result<JwkSet, AuthError> {
        let mut response = self
            .client
            .get(&self.jwks_url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|_| AuthError::Unavailable)?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| AuthError::Unavailable)? {
            if bytes.len().saturating_add(chunk.len()) > MAX_JWKS_BYTES {
                return Err(AuthError::Unavailable);
            }
            bytes.extend_from_slice(&chunk);
        }
        let mut set: JwkSet = serde_json::from_slice(&bytes).map_err(|_| AuthError::Unavailable)?;
        if set.keys.len() > 32 {
            return Err(AuthError::Unavailable);
        }
        set.keys.retain(|key| {
            key.common
                .key_id
                .as_ref()
                .is_some_and(|id| !id.is_empty() && id.len() <= 256)
                && key
                    .common
                    .key_algorithm
                    .is_none_or(|alg| alg == jsonwebtoken::jwk::KeyAlgorithm::RS256)
                && matches!(
                    key.algorithm,
                    jsonwebtoken::jwk::AlgorithmParameters::RSA(_)
                )
                && key
                    .common
                    .public_key_use
                    .as_ref()
                    .is_none_or(|usage| *usage == jsonwebtoken::jwk::PublicKeyUse::Signature)
                && key
                    .common
                    .key_operations
                    .as_ref()
                    .is_none_or(|ops| ops.contains(&jsonwebtoken::jwk::KeyOperations::Verify))
                && DecodingKey::from_jwk(key).is_ok()
        });
        if set.keys.is_empty() {
            return Err(AuthError::Unavailable);
        }
        Ok(set)
    }
}

#[cfg(test)]
mod tests;
