use std::{
    path::Path,
    time::{Duration, Instant},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::{AuthConfig, AuthError, Session, ca_cert_path};

pub(super) const SCOPE: &str = "openid offline_access email profile";
const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(5);

pub(super) fn generate_pkce() -> Result<(String, String), AuthError> {
    let verifier = random_value("PKCE verifier")?;
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    Ok((verifier, challenge))
}

pub(super) fn random_value(label: &str) -> Result<String, AuthError> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|error| AuthError::OAuth(format!("could not generate {label}: {error}")))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

#[derive(Deserialize)]
pub(super) struct DeviceAuthorization {
    #[serde(skip)]
    verifier: String,
    device_code: String,
    user_code: String,
    verification_uri: String,
    verification_uri_complete: Option<String>,
    expires_in: u64,
    interval: Option<u64>,
}

impl DeviceAuthorization {
    pub(super) fn user_code(&self) -> &str {
        &self.user_code
    }

    pub(super) fn verification_uri(&self) -> &str {
        &self.verification_uri
    }

    pub(super) fn verification_uri_complete(&self) -> Option<&str> {
        self.verification_uri_complete.as_deref()
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: u64,
}

pub(super) fn refresh(
    provider: &AuthConfig,
    refresh_token: &str,
    now: u64,
) -> Result<Session, AuthError> {
    let agent = oauth_agent()?;
    let (status, body) = form_post(
        &agent,
        &format!("{}/{}", provider.issuer, provider.token_path),
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", provider.client_id.as_str()),
        ],
    )?;
    if !(200..300).contains(&status) {
        return Err(if status == 400 || status == 401 {
            AuthError::SessionExpired
        } else {
            AuthError::OAuth(format!("token endpoint returned HTTP {status}"))
        });
    }
    let mut token: TokenResponse =
        serde_json::from_str(&body).map_err(|error| AuthError::OAuth(error.to_string()))?;
    token
        .refresh_token
        .get_or_insert_with(|| refresh_token.to_owned());
    session_from_token(token, provider, now)
}

pub(super) fn start_device(provider: &AuthConfig) -> Result<DeviceAuthorization, AuthError> {
    let (verifier, challenge) = generate_pkce()?;
    let agent = oauth_agent()?;
    let (status, body) = form_post(
        &agent,
        &format!("{}/{}", provider.issuer, provider.device_path),
        &[
            ("client_id", provider.client_id.as_str()),
            ("scope", SCOPE),
            ("code_challenge", challenge.as_str()),
            ("code_challenge_method", "S256"),
            ("audience", provider.audience.as_str()),
        ],
    )?;
    if !(200..300).contains(&status) {
        return Err(AuthError::OAuth(format!(
            "device authorization endpoint returned HTTP {status}"
        )));
    }
    let mut authorization: DeviceAuthorization =
        serde_json::from_str(&body).map_err(|error| AuthError::OAuth(error.to_string()))?;
    authorization.verifier = verifier;
    Ok(authorization)
}

pub(super) fn exchange_authorization_code(
    provider: &AuthConfig,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
    now: u64,
) -> Result<Session, AuthError> {
    let agent = oauth_agent()?;
    let (status, body) = form_post(
        &agent,
        &format!("{}/{}", provider.issuer, provider.token_path),
        &[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("code_verifier", verifier),
            ("client_id", provider.client_id.as_str()),
            ("redirect_uri", redirect_uri),
        ],
    )?;
    if !(200..300).contains(&status) {
        return Err(AuthError::OAuth(format!(
            "browser token endpoint returned HTTP {status}"
        )));
    }
    let token: TokenResponse =
        serde_json::from_str(&body).map_err(|error| AuthError::OAuth(error.to_string()))?;
    session_from_token(token, provider, now)
}

pub(super) fn poll_device(
    provider: &AuthConfig,
    authorization: &DeviceAuthorization,
    now: u64,
) -> Result<Session, AuthError> {
    let agent = oauth_agent()?;
    let deadline = Instant::now()
        .checked_add(Duration::from_secs(authorization.expires_in))
        .ok_or_else(|| AuthError::OAuth("device authorization expiry overflowed".to_owned()))?;
    let mut interval = authorization
        .interval
        .map_or(DEFAULT_POLL_INTERVAL, Duration::from_secs);
    loop {
        if Instant::now() >= deadline {
            return Err(AuthError::OAuth("device authorization expired".to_owned()));
        }
        let (status, body) = form_post(
            &agent,
            &format!("{}/{}", provider.issuer, provider.token_path),
            &[
                ("grant_type", DEVICE_GRANT),
                ("device_code", &authorization.device_code),
                ("code_verifier", &authorization.verifier),
                ("client_id", provider.client_id.as_str()),
            ],
        )?;
        if (200..300).contains(&status) {
            let token: TokenResponse =
                serde_json::from_str(&body).map_err(|error| AuthError::OAuth(error.to_string()))?;
            return session_from_token(token, provider, now);
        }
        let code = serde_json::from_str::<OAuthError>(&body)
            .map(|error| error.error)
            .unwrap_or_default();
        match code.as_str() {
            "authorization_pending" => {}
            "slow_down" => interval = interval.saturating_add(Duration::from_secs(5)),
            "access_denied" => {
                return Err(AuthError::OAuth(
                    "device authorization was denied".to_owned(),
                ));
            }
            "expired_token" => {
                return Err(AuthError::OAuth("device authorization expired".to_owned()));
            }
            _ => {
                return Err(AuthError::OAuth(format!(
                    "device token endpoint returned HTTP {status}"
                )));
            }
        }
        std::thread::sleep(interval.min(deadline.saturating_duration_since(Instant::now())));
    }
}

#[derive(Deserialize)]
struct OAuthError {
    error: String,
}

fn oauth_agent() -> Result<ureq::Agent, AuthError> {
    let ca_path = ca_cert_path()?;
    oauth_agent_with_ca(ca_path.as_deref())
}

fn oauth_agent_with_ca(ca_path: Option<&Path>) -> Result<ureq::Agent, AuthError> {
    let mut builder = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(30)));
    if let Some(path) = ca_path {
        let pem = std::fs::read(path).map_err(|error| {
            AuthError::OAuth(format!(
                "could not read SSL_CERT_FILE {}: {error}",
                path.display()
            ))
        })?;
        let mut certificates = Vec::new();
        for item in ureq::tls::parse_pem(&pem) {
            if let ureq::tls::PemItem::Certificate(certificate) = item.map_err(|error| {
                AuthError::OAuth(format!("could not parse SSL_CERT_FILE: {error}"))
            })? {
                certificates.push(certificate);
            }
        }
        if certificates.is_empty() {
            return Err(AuthError::OAuth(
                "SSL_CERT_FILE contains no certificates".to_owned(),
            ));
        }
        builder = builder.tls_config(
            ureq::tls::TlsConfig::builder()
                .root_certs(ureq::tls::RootCerts::new_with_certs(&certificates))
                .build(),
        );
    }
    Ok(builder.build().new_agent())
}

fn form_post(
    agent: &ureq::Agent,
    url: &str,
    parameters: &[(&str, &str)],
) -> Result<(u16, String), AuthError> {
    let mut response = agent
        .post(url)
        .send_form(parameters.iter().copied())
        .map_err(|error| AuthError::OAuth(error.to_string()))?;
    let status = response.status().as_u16();
    let body = response
        .body_mut()
        .read_to_string()
        .map_err(|error| AuthError::OAuth(error.to_string()))?;
    Ok((status, body))
}

fn session_from_token(
    token: TokenResponse,
    provider: &AuthConfig,
    now: u64,
) -> Result<Session, AuthError> {
    let refresh_token = token
        .refresh_token
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AuthError::OAuth("OAuth response omitted a refresh token".to_owned()))?;
    let expires_at = now
        .checked_add(token.expires_in)
        .ok_or_else(|| AuthError::OAuth("token expiry overflowed".to_owned()))?;
    Ok(Session {
        access_token: token.access_token,
        refresh_token,
        expires_at,
        issuer: provider.issuer.clone(),
        client_id: provider.client_id.clone(),
        audience: provider.audience.clone(),
    })
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    #[test]
    fn oauth_agent_rejects_an_invalid_explicit_ca_file() -> Result<(), Box<dyn std::error::Error>> {
        let mut certificate = tempfile::NamedTempFile::new()?;
        certificate.write_all(b"not a certificate")?;

        assert!(oauth_agent_with_ca(Some(certificate.path())).is_err());
        Ok(())
    }
}
