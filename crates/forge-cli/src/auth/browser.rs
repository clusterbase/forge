use std::{io, time::Duration};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::{Instant, timeout_at},
};

use super::{AuthError, Session, oauth, unix_now};

const CALLBACK_PORTS: [u16; 2] = [49_154, 49_155];
const CALLBACK_TIMEOUT: Duration = Duration::from_mins(5);
const MAX_CALLBACK_REQUEST_BYTES: usize = 8 * 1_024;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum OpenPolicy {
    Manual,
    Automatic,
}

struct PendingAuthorization {
    listener: TcpListener,
    redirect_uri: String,
    verifier: String,
    state: String,
    authorization_url: url::Url,
}

impl PendingAuthorization {
    async fn begin(issuer: &str) -> Result<Self, AuthError> {
        let listener = bind_callback().await?;
        let port = listener
            .local_addr()
            .map_err(|error| AuthError::OAuth(error.to_string()))?
            .port();
        let redirect_uri = format!("http://127.0.0.1:{port}/callback");
        let (verifier, challenge) = generate_pkce()?;
        let state = random_value("OAuth state")?;
        let authorization_url = authorization_url(issuer, &redirect_uri, &state, &challenge)?;
        Ok(Self {
            listener,
            redirect_uri,
            verifier,
            state,
            authorization_url,
        })
    }
}

pub(super) async fn login(issuer: &str, policy: OpenPolicy) -> Result<Session, AuthError> {
    let pending = PendingAuthorization::begin(issuer).await?;
    open_login_url(
        pending.authorization_url.as_str(),
        policy,
        |url| webbrowser::open(url).map_err(|error| error.to_string()),
        &mut io::stderr().lock(),
    )?;
    let code = wait_for_callback(pending.listener, &pending.state).await?;
    let issuer = issuer.to_owned();
    tokio::task::spawn_blocking(move || {
        oauth::exchange_authorization_code(
            &issuer,
            &code,
            &pending.verifier,
            &pending.redirect_uri,
            unix_now()?,
        )
    })
    .await
    .map_err(|error| AuthError::OAuth(error.to_string()))?
}

fn open_login_url(
    url: &str,
    policy: OpenPolicy,
    opener: impl FnOnce(&str) -> Result<(), String>,
    diagnostics: &mut impl io::Write,
) -> Result<(), AuthError> {
    match opener(url) {
        Ok(()) => writeln!(
            diagnostics,
            "Opening browser to log in...\nIf it did not open on this machine, open:\n  {url}"
        )
        .map_err(AuthError::Output),
        Err(_) if policy == OpenPolicy::Manual => writeln!(
            diagnostics,
            "Could not open a browser. Open this same-machine callback URL:\n  {url}"
        )
        .map_err(AuthError::Output),
        Err(_) => Err(AuthError::BrowserUnavailable),
    }
}

async fn bind_callback() -> Result<TcpListener, AuthError> {
    for port in CALLBACK_PORTS {
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", port)).await {
            return Ok(listener);
        }
    }
    Err(AuthError::BrowserUnavailable)
}

fn generate_pkce() -> Result<(String, String), AuthError> {
    let verifier = random_value("PKCE verifier")?;
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    Ok((verifier, challenge))
}

fn random_value(label: &str) -> Result<String, AuthError> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|error| AuthError::OAuth(format!("could not generate {label}: {error}")))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn authorization_url(
    issuer: &str,
    redirect_uri: &str,
    state: &str,
    challenge: &str,
) -> Result<url::Url, AuthError> {
    let mut url = url::Url::parse(&format!("{issuer}/oauth2/auth"))
        .map_err(|error| AuthError::OAuth(error.to_string()))?;
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", oauth::CLIENT_ID)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("scope", oauth::SCOPE)
        .append_pair("audience", oauth::AUDIENCE)
        .append_pair("state", state)
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256");
    Ok(url)
}

async fn wait_for_callback(
    listener: TcpListener,
    expected_state: &str,
) -> Result<String, AuthError> {
    wait_for_callback_until(listener, expected_state, Instant::now() + CALLBACK_TIMEOUT).await
}

async fn wait_for_callback_until(
    listener: TcpListener,
    expected_state: &str,
    deadline: Instant,
) -> Result<String, AuthError> {
    loop {
        let (mut stream, _) = timeout_at(deadline, listener.accept())
            .await
            .map_err(|_| AuthError::OAuth("browser login timed out".to_owned()))?
            .map_err(|error| AuthError::OAuth(error.to_string()))?;
        let callback = timeout_at(deadline, read_callback(&mut stream, expected_state))
            .await
            .map_err(|_| AuthError::OAuth("browser login timed out".to_owned()))?;
        match callback {
            Ok(Some(code)) => {
                write_response(
                    &mut stream,
                    200,
                    "Forge login complete. You can close this tab.",
                )
                .await?;
                return Ok(code);
            }
            Ok(None) => {
                write_response(&mut stream, 400, "Invalid Forge login callback.").await?;
            }
            Err(error) => {
                write_response(&mut stream, 400, "Forge login was not completed.").await?;
                return Err(error);
            }
        }
    }
}

async fn read_callback(
    stream: &mut TcpStream,
    expected_state: &str,
) -> Result<Option<String>, AuthError> {
    let mut bytes = Vec::new();
    let header_length = loop {
        if let Some(position) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
        if bytes.len() == MAX_CALLBACK_REQUEST_BYTES {
            return Ok(None);
        }
        let mut chunk = [0_u8; 1_024];
        let read_limit = chunk.len().min(MAX_CALLBACK_REQUEST_BYTES - bytes.len());
        let length = stream
            .read(&mut chunk[..read_limit])
            .await
            .map_err(|error| AuthError::OAuth(error.to_string()))?;
        if length == 0 {
            return Ok(None);
        }
        bytes.extend_from_slice(&chunk[..length]);
    };
    let request = std::str::from_utf8(&bytes[..header_length]).map_err(|_| {
        AuthError::OAuth("browser callback contained invalid HTTP bytes".to_owned())
    })?;
    let mut fields = request
        .lines()
        .next()
        .unwrap_or_default()
        .split_whitespace();
    if fields.next() != Some("GET") {
        return Ok(None);
    }
    let Some(target) = fields.next() else {
        return Ok(None);
    };
    let url = url::Url::parse(&format!("http://localhost{target}"))
        .map_err(|error| AuthError::OAuth(error.to_string()))?;
    if url.path() != "/callback" {
        return Ok(None);
    }
    let value = |name: &str| {
        url.query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    };
    if value("state").as_deref() != Some(expected_state) {
        return Ok(None);
    }
    if let Some(error) = value("error") {
        return Err(AuthError::OAuth(format!(
            "browser authorization failed: {error}"
        )));
    }
    Ok(value("code").filter(|code| !code.is_empty()))
}

async fn write_response(
    stream: &mut TcpStream,
    status: u16,
    message: &str,
) -> Result<(), AuthError> {
    let reason = if status == 200 { "OK" } else { "Bad Request" };
    let body = format!("<!doctype html><title>Forge</title><p>{message}</p>");
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(response.as_bytes())
        .await
        .map_err(|error| AuthError::OAuth(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_browser_mode_prints_the_url_when_opening_fails() -> Result<(), AuthError> {
        let mut diagnostics = Vec::new();
        open_login_url(
            "https://accounts.example/oauth2/auth?state=test",
            OpenPolicy::Manual,
            |_| Err("browser unavailable".to_owned()),
            &mut diagnostics,
        )?;

        let text =
            String::from_utf8(diagnostics).map_err(|error| AuthError::OAuth(error.to_string()))?;
        assert!(text.contains("https://accounts.example/oauth2/auth?state=test"));
        Ok(())
    }

    #[test]
    fn connected_callback_cannot_outlive_the_login_deadline() -> Result<(), AuthError> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| AuthError::OAuth(error.to_string()))?
            .block_on(async {
                let listener = TcpListener::bind("127.0.0.1:0")
                    .await
                    .map_err(|error| AuthError::OAuth(error.to_string()))?;
                let address = listener
                    .local_addr()
                    .map_err(|error| AuthError::OAuth(error.to_string()))?;
                let _stalled = TcpStream::connect(address)
                    .await
                    .map_err(|error| AuthError::OAuth(error.to_string()))?;

                let result = wait_for_callback_until(
                    listener,
                    "expected-state",
                    Instant::now() + Duration::from_millis(25),
                )
                .await;
                let Err(error) = result else {
                    return Err(AuthError::OAuth(
                        "silent browser callback was accepted".to_owned(),
                    ));
                };
                assert!(error.to_string().contains("browser login timed out"));
                Ok(())
            })
    }
}
