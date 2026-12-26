//! Forge CLI authentication state.

use std::{
    env, fs,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::{AuthConfig, state_directory};

mod browser;
mod lock;
mod oauth;

use lock::AuthLock;

const ISSUER_ENV: &str = "FORGE_AUTH_ISSUER";
const CA_CERT_ENV: &str = "SSL_CERT_FILE";
const SESSION_FILE: &str = "session.json";
const EXPIRY_SKEW_SECONDS: u64 = 60;

#[derive(Deserialize, Serialize)]
pub(super) struct Session {
    access_token: String,
    refresh_token: String,
    expires_at: u64,
    issuer: String,
    client_id: String,
    audience: String,
}

#[derive(Debug, Error)]
pub(super) enum AuthError {
    #[error(transparent)]
    Config(#[from] crate::config::ConfigError),
    #[error("could not read Forge session: {0}")]
    Read(#[source] std::io::Error),
    #[error("could not parse Forge session: {0}")]
    Parse(#[source] serde_json::Error),
    #[error("could not remove Forge session: {0}")]
    Remove(#[source] std::io::Error),
    #[error("could not save Forge session: {0}")]
    Save(#[source] std::io::Error),
    #[error("could not serialize Forge session: {0}")]
    Serialize(#[source] serde_json::Error),
    #[error("could not write authentication output: {0}")]
    Output(#[source] std::io::Error),
    #[error("invalid Forge OAuth issuer: {0}")]
    InvalidIssuer(String),
    #[error("OAuth profile changed. Run `forge auth logout` and then `forge auth login`.")]
    ProfileMismatch,
    #[error("Forge session has expired; run `forge auth login`")]
    SessionExpired,
    #[error("not logged in; run `forge auth login`")]
    NotLoggedIn,
    #[error("Forge OAuth request failed: {0}")]
    OAuth(String),
    #[error("could not determine the current time")]
    InvalidClock,
    #[error("could not acquire the Forge authentication lock: {0}")]
    Lock(String),
    #[error(
        "a saved Forge session already exists; use `forge auth status`, or intentionally replace it with `forge auth login --replace-session`"
    )]
    SessionExists,
    #[error("browser login is not implemented")]
    BrowserUnavailable,
    #[error("refusing to replace the saved Forge session without an interactive terminal")]
    ReplacementNeedsTerminal,
    #[error("session replacement cancelled; confirmation did not match")]
    ReplacementCancelled,
}

pub(super) fn write_status(output: &mut impl Write) -> Result<(), AuthError> {
    if let Ok(token) = env::var("FORGE_TOKEN")
        && !token.is_empty()
    {
        return writeln!(output, "using environment credential").map_err(AuthError::Output);
    }
    match current_session()? {
        Some(session) => {
            writeln!(output, "logged in").map_err(AuthError::Output)?;
            writeln!(output, "issuer {}", session.issuer).map_err(AuthError::Output)?;
            writeln!(output, "expires-at {}", session.expires_at).map_err(AuthError::Output)
        }
        None => writeln!(output, "not logged in").map_err(AuthError::Output),
    }
}

pub(super) fn access_token() -> Result<String, AuthError> {
    if let Ok(token) = env::var("FORGE_TOKEN")
        && !token.is_empty()
    {
        return Ok(token);
    }
    current_session()?
        .map(|session| session.access_token)
        .ok_or(AuthError::NotLoggedIn)
}

pub(super) async fn login(
    device: bool,
    browser: bool,
    replace_session: bool,
) -> Result<(), AuthError> {
    let state = state_directory()?;
    let _login_lock = AuthLock::login(&state)?;
    if load_session()?.is_some() {
        if !replace_session {
            return Err(AuthError::SessionExists);
        }
        confirm_replacement()?;
    }
    let provider = active_provider()?;
    let session = if device {
        run_device_login(provider).await?
    } else if browser {
        browser::login(&provider, browser::OpenPolicy::Manual).await?
    } else if automatic_device_login() {
        run_device_login(provider).await?
    } else {
        match browser::login(&provider, browser::OpenPolicy::Automatic).await {
            Ok(session) => session,
            Err(AuthError::BrowserUnavailable) => run_device_login(provider).await?,
            Err(error) => return Err(error),
        }
    };
    save_session(&session)
}

fn confirm_replacement() -> Result<(), AuthError> {
    if !io::stdin().is_terminal() {
        return Err(AuthError::ReplacementNeedsTerminal);
    }
    let mut stderr = io::stderr().lock();
    write!(
        stderr,
        "Type `replace Forge session` to replace the saved credential: "
    )
    .map_err(AuthError::Output)?;
    stderr.flush().map_err(AuthError::Output)?;
    let mut confirmation = String::new();
    io::stdin()
        .read_line(&mut confirmation)
        .map_err(AuthError::Read)?;
    if confirmation.trim() == "replace Forge session" {
        Ok(())
    } else {
        Err(AuthError::ReplacementCancelled)
    }
}

async fn run_device_login(provider: AuthConfig) -> Result<Session, AuthError> {
    tokio::task::spawn_blocking(move || device_login(&provider))
        .await
        .map_err(|error| AuthError::OAuth(error.to_string()))?
}

fn device_login(provider: &AuthConfig) -> Result<Session, AuthError> {
    let authorization = oauth::start_device(provider)?;
    let mut stderr = io::stderr().lock();
    writeln!(stderr, "To sign in, open this URL in your browser:").map_err(AuthError::Output)?;
    if let Some(complete) = authorization.verification_uri_complete() {
        writeln!(stderr, "  {complete}").map_err(AuthError::Output)?;
        writeln!(
            stderr,
            "  (or visit {} and enter code {})",
            authorization.verification_uri(),
            authorization.user_code()
        )
        .map_err(AuthError::Output)?;
    } else {
        writeln!(stderr, "  {}", authorization.verification_uri()).map_err(AuthError::Output)?;
        writeln!(stderr, "and enter code: {}", authorization.user_code())
            .map_err(AuthError::Output)?;
    }
    writeln!(stderr, "Waiting for approval...").map_err(AuthError::Output)?;
    oauth::poll_device(provider, &authorization, unix_now()?)
}

fn automatic_device_login() -> bool {
    env::var_os("SSH_CONNECTION").is_some()
        || env::var_os("SSH_CLIENT").is_some()
        || env::var_os("SSH_TTY").is_some()
        || env::var_os("MOSH_CONNECTION").is_some()
        || (cfg!(target_os = "linux")
            && env::var_os("DISPLAY").is_none()
            && env::var_os("WAYLAND_DISPLAY").is_none())
}

pub(super) fn logout() -> Result<(), AuthError> {
    let _lock = AuthLock::logout(&state_directory()?)?;
    match fs::remove_file(session_path()?) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(AuthError::Remove(error)),
    }
}

fn load_session() -> Result<Option<Session>, AuthError> {
    let raw = match fs::read_to_string(session_path()?) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(AuthError::Read(error)),
    };
    serde_json::from_str(&raw)
        .map(Some)
        .map_err(AuthError::Parse)
}

fn current_session() -> Result<Option<Session>, AuthError> {
    let Some(session) = load_session()? else {
        return Ok(None);
    };
    let active = active_provider()?;
    ensure_session_profile(&session, &active)?;
    let now = unix_now()?;
    if session.expires_at > now.saturating_add(EXPIRY_SKEW_SECONDS) {
        return Ok(Some(session));
    }
    if session.refresh_token.is_empty() {
        return Err(AuthError::SessionExpired);
    }

    let _lock = AuthLock::refresh(&state_directory()?)?;
    let session = load_session()?.ok_or(AuthError::SessionExpired)?;
    ensure_session_profile(&session, &active)?;
    if session.expires_at > unix_now()?.saturating_add(EXPIRY_SKEW_SECONDS) {
        return Ok(Some(session));
    }
    let refreshed = oauth::refresh(&active, &session.refresh_token, unix_now()?)?;
    save_session(&refreshed)?;
    Ok(Some(refreshed))
}

fn ensure_session_profile(session: &Session, active: &AuthConfig) -> Result<(), AuthError> {
    if session.issuer != active.issuer
        || session.client_id != active.client_id
        || session.audience != active.audience
    {
        return Err(AuthError::ProfileMismatch);
    }
    Ok(())
}

fn save_session(session: &Session) -> Result<(), AuthError> {
    let path = session_path()?;
    let parent = path
        .parent()
        .ok_or_else(|| AuthError::Save(io::Error::other("session path has no parent directory")))?;
    fs::create_dir_all(parent).map_err(AuthError::Save)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent).map_err(AuthError::Save)?;
    set_owner_only(temporary.path())?;
    serde_json::to_writer(&mut temporary, session).map_err(AuthError::Serialize)?;
    temporary.flush().map_err(AuthError::Save)?;
    temporary.as_file().sync_all().map_err(AuthError::Save)?;
    temporary
        .persist(path)
        .map_err(|error| AuthError::Save(error.error))?;
    Ok(())
}

#[cfg(unix)]
fn set_owner_only(path: &Path) -> Result<(), AuthError> {
    use std::os::unix::fs::PermissionsExt;

    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(AuthError::Save)
}

#[cfg(not(unix))]
fn set_owner_only(_path: &Path) -> Result<(), AuthError> {
    Ok(())
}

fn active_provider() -> Result<AuthConfig, AuthError> {
    let mut config = crate::config::auth()?;
    match env::var(ISSUER_ENV) {
        Ok(issuer) => config.issuer = issuer,
        Err(env::VarError::NotPresent) => {}
        Err(error) => return Err(AuthError::InvalidIssuer(error.to_string())),
    }
    validate_issuer(&config.issuer)?;
    if config.client_id.is_empty()
        || config.audience.is_empty()
        || [
            &config.authorization_path,
            &config.token_path,
            &config.device_path,
        ]
        .iter()
        .any(|path| {
            path.split('/').any(|part| matches!(part, "" | "." | ".."))
                || path.contains(['?', '#', '\\', '%'])
        })
    {
        return Err(AuthError::InvalidIssuer(
            "expected client ID, audience and relative OAuth endpoint paths".into(),
        ));
    }
    Ok(config)
}

pub(super) fn ca_cert_path() -> Result<Option<PathBuf>, AuthError> {
    Ok(env::var_os(CA_CERT_ENV)
        .map(PathBuf::from)
        .or(crate::config::auth()?.ca_cert))
}

fn validate_issuer(issuer: &str) -> Result<(), AuthError> {
    let url =
        url::Url::parse(issuer).map_err(|error| AuthError::InvalidIssuer(error.to_string()))?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || issuer.ends_with('/')
    {
        return Err(AuthError::InvalidIssuer(
            "issuer must omit user information, query, fragment and trailing slash".to_owned(),
        ));
    }
    let host = url
        .host_str()
        .ok_or_else(|| AuthError::InvalidIssuer("issuer must include a host".to_owned()))?;
    match url.scheme() {
        "https" => Ok(()),
        "http" if matches!(host, "localhost" | "127.0.0.1" | "::1") => Ok(()),
        _ => Err(AuthError::InvalidIssuer(
            "issuer must use HTTPS, except for a loopback test server".to_owned(),
        )),
    }
}

fn unix_now() -> Result<u64, AuthError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| AuthError::InvalidClock)
        .map(|duration| duration.as_secs())
}

fn session_path() -> Result<PathBuf, AuthError> {
    Ok(state_directory()?.join(SESSION_FILE))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_filename_is_not_a_credential() {
        assert_eq!(SESSION_FILE, "session.json");
    }
}
