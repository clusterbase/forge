//! Persistent Forge CLI configuration and state location.

use std::{env, fs, path::PathBuf};

use serde::Deserialize;
use thiserror::Error;

const STATE_DIRECTORY_ENV: &str = "FORGE_STATE_DIR";
const CONFIG_FILE: &str = "config.toml";

#[derive(Debug, Error)]
pub(super) enum ConfigError {
    #[error("could not locate the user home directory")]
    MissingHome,
    #[error("could not read Forge config: {0}")]
    Read(#[source] std::io::Error),
    #[error("could not parse Forge config: {0}")]
    Parse(#[source] toml_edit::de::Error),
    #[error("invalid Forge config: {0}")]
    Invalid(String),
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    server: Option<String>,
    #[serde(default)]
    auth: AuthConfig,
}

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct AuthConfig {
    pub(super) issuer: String,
    pub(super) client_id: String,
    pub(super) audience: String,
    pub(super) authorization_path: String,
    pub(super) token_path: String,
    pub(super) device_path: String,
    pub(super) ca_cert: Option<PathBuf>,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            issuer: "https://accounts.clusterbase.ai".into(),
            client_id: "cluster-forge".into(),
            audience: "agent-api".into(),
            authorization_path: "oauth2/auth".into(),
            token_path: "oauth2/token".into(),
            device_path: "oauth2/device/auth".into(),
            ca_cert: None,
        }
    }
}

pub(super) fn server() -> Result<Option<String>, ConfigError> {
    if let Ok(server) = env::var("FORGE_SERVER")
        && !server.is_empty()
    {
        return Ok(Some(server));
    }
    load().map(|config| config.server)
}

pub(super) fn auth() -> Result<AuthConfig, ConfigError> {
    load().map(|config| config.auth)
}

fn load() -> Result<ConfigFile, ConfigError> {
    let path = state_directory()?.join(CONFIG_FILE);
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ConfigFile::default());
        }
        Err(error) => return Err(ConfigError::Read(error)),
    };
    let config: ConfigFile = toml_edit::de::from_str(&raw).map_err(ConfigError::Parse)?;
    if let Some(path) = config.auth.ca_cert.as_deref()
        && !path.is_absolute()
    {
        return Err(ConfigError::Invalid(
            "auth.ca_cert must be an absolute path".to_owned(),
        ));
    }
    Ok(config)
}

pub(super) fn state_directory() -> Result<PathBuf, ConfigError> {
    match env::var_os(STATE_DIRECTORY_ENV) {
        Some(path) if !path.is_empty() => Ok(PathBuf::from(path)),
        _ => home::home_dir()
            .ok_or(ConfigError::MissingHome)
            .map(|home| home.join(".forge")),
    }
}
