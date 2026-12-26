use std::{path::PathBuf, time::Duration};

use forge_objects::ObjectStoreConfig;
use sha2::{Digest as _, Sha256};
use thiserror::Error;

/// File-backed process configuration for `PostgreSQL`, immutable storage, and disposable caches.
pub struct RuntimeConfig {
    source_revision: String,
    http_listen_address: std::net::SocketAddr,
    grpc_listen_address: std::net::SocketAddr,
    database_host: String,
    database_port: u16,
    database_name: String,
    database_user: String,
    database_password: String,
    object_store: ObjectStoreConfig,
    cursor_secret: String,
    cache_directory: PathBuf,
    ram_cache_bytes: u64,
    nvme_cache_bytes: u64,
    oidc_issuer: String,
    oidc_jwks_url: String,
    oidc_audience: String,
    web_directory: PathBuf,
    web_oauth_client_id: String,
    cluster_logout_url: Option<String>,
    infra_identity_url: Option<String>,
    infra_ca_cert: Option<PathBuf>,
}

impl RuntimeConfig {
    /// Reads the complete runtime contract from environment variables.
    ///
    /// # Errors
    ///
    /// Returns a typed error when a required value is absent or malformed.
    pub fn from_environment() -> Result<Self, RuntimeConfigError> {
        let mut secrets = std::collections::HashMap::new();
        for name in [
            "FORGE_DB_PASSWORD",
            "FORGE_CURSOR_SECRET",
            "FORGE_S3_SECRET_KEY",
        ] {
            if let Some(path) = std::env::var_os(format!("{name}_FILE")) {
                if std::env::var_os(name).is_some() {
                    return Err(RuntimeConfigError::Invalid { name });
                }
                let value = std::fs::read_to_string(path)
                    .map_err(|_| RuntimeConfigError::Invalid { name })?;
                secrets.insert(name, value.trim_end_matches(['\r', '\n']).to_owned());
            }
        }
        Self::from_lookup(|name| {
            secrets
                .get(name)
                .cloned()
                .or_else(|| std::env::var(name).ok())
        })
    }

    /// Returns the immutable source revision represented by this process image.
    #[must_use]
    pub fn source_revision(&self) -> &str {
        &self.source_revision
    }

    /// Returns the smart HTTP and health socket address.
    #[must_use]
    pub const fn http_listen_address(&self) -> std::net::SocketAddr {
        self.http_listen_address
    }

    /// Returns the native gRPC socket address.
    #[must_use]
    pub const fn grpc_listen_address(&self) -> std::net::SocketAddr {
        self.grpc_listen_address
    }

    /// Builds credential-safe `PostgreSQL` client configuration.
    #[must_use]
    pub fn postgres_config(&self) -> tokio_postgres::Config {
        let mut config = tokio_postgres::Config::new();
        config
            .host(&self.database_host)
            .port(self.database_port)
            .dbname(&self.database_name)
            .user(&self.database_user)
            .password(&self.database_password)
            .connect_timeout(Duration::from_secs(10));
        config
    }

    /// Returns the explicitly selected authoritative object-store configuration.
    #[must_use]
    pub fn object_store_config(&self) -> ObjectStoreConfig {
        self.object_store.clone()
    }

    /// Derives the stable, domain-separated key used to authenticate pagination cursors.
    #[must_use]
    pub fn history_cursor_key(&self) -> [u8; 32] {
        Sha256::digest(
            [
                b"forge-history-cursor-v1\0".as_slice(),
                self.cursor_secret.as_bytes(),
            ]
            .concat(),
        )
        .into()
    }

    /// Returns the dedicated disposable-cache parent directory.
    #[must_use]
    pub fn cache_directory(&self) -> &std::path::Path {
        &self.cache_directory
    }

    /// Returns the in-memory cache byte budget.
    #[must_use]
    pub const fn ram_cache_bytes(&self) -> u64 {
        self.ram_cache_bytes
    }

    /// Returns the local-disk cache byte budget.
    #[must_use]
    pub const fn nvme_cache_bytes(&self) -> u64 {
        self.nvme_cache_bytes
    }

    /// Returns the public OIDC issuer expected in access tokens.
    #[must_use]
    pub fn oidc_issuer(&self) -> &str {
        &self.oidc_issuer
    }

    /// Returns the in-cluster OIDC JWKS endpoint.
    #[must_use]
    pub fn oidc_jwks_url(&self) -> &str {
        &self.oidc_jwks_url
    }

    /// Returns the required Forge control-plane token audience.
    #[must_use]
    pub fn oidc_audience(&self) -> &str {
        &self.oidc_audience
    }

    /// Returns the production browser asset directory.
    #[must_use]
    pub fn web_directory(&self) -> &std::path::Path {
        &self.web_directory
    }

    /// Returns the public OAuth client identifier used by the browser app.
    #[must_use]
    pub fn web_oauth_client_id(&self) -> &str {
        &self.web_oauth_client_id
    }

    /// Cluster Auth sign-out endpoint for deployments using its browser session.
    #[must_use]
    pub fn cluster_logout_url(&self) -> Option<&str> {
        self.cluster_logout_url.as_deref()
    }

    /// Optional authenticated Infra identity endpoint for managed VM callers.
    #[must_use]
    pub fn infra_identity_url(&self) -> Option<&str> {
        self.infra_identity_url.as_deref()
    }

    /// Optional private root CA used for the Infra identity endpoint.
    #[must_use]
    pub fn infra_ca_cert(&self) -> Option<&std::path::Path> {
        self.infra_ca_cert.as_deref()
    }

    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, RuntimeConfigError> {
        let required = |name| {
            lookup(name)
                .filter(|value| !value.is_empty())
                .ok_or(RuntimeConfigError::Missing(name))
        };
        Ok(Self {
            http_listen_address: parse(
                "FORGE_HTTP_LISTEN_ADDR",
                &required("FORGE_HTTP_LISTEN_ADDR")?,
            )?,
            grpc_listen_address: parse(
                "FORGE_GRPC_LISTEN_ADDR",
                &required("FORGE_GRPC_LISTEN_ADDR")?,
            )?,
            source_revision: required("FORGE_SOURCE_REVISION")?,
            database_host: required("FORGE_DB_HOST")?,
            database_port: parse("FORGE_DB_PORT", &required("FORGE_DB_PORT")?)?,
            database_name: required("FORGE_DB_NAME")?,
            database_user: required("FORGE_DB_USER")?,
            database_password: required("FORGE_DB_PASSWORD")?,
            object_store: match required("FORGE_OBJECT_BACKEND")?.as_str() {
                "s3" => ObjectStoreConfig::s3(
                    required("FORGE_S3_ENDPOINT")?,
                    required("FORGE_OBJECT_BUCKET")?,
                    required("FORGE_S3_REGION")?,
                    required("FORGE_S3_ACCESS_KEY")?,
                    required("FORGE_S3_SECRET_KEY")?,
                ),
                "gcs" => ObjectStoreConfig::gcs(required("FORGE_OBJECT_BUCKET")?),
                _ => {
                    return Err(RuntimeConfigError::Invalid {
                        name: "FORGE_OBJECT_BACKEND",
                    });
                }
            },
            cursor_secret: {
                let secret = required("FORGE_CURSOR_SECRET")?;
                if secret.len() != 64 || !secret.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    return Err(RuntimeConfigError::Invalid {
                        name: "FORGE_CURSOR_SECRET",
                    });
                }
                secret
            },
            cache_directory: PathBuf::from(required("FORGE_CACHE_DIR")?),
            ram_cache_bytes: parse("FORGE_RAM_CACHE_BYTES", &required("FORGE_RAM_CACHE_BYTES")?)?,
            nvme_cache_bytes: parse(
                "FORGE_NVME_CACHE_BYTES",
                &required("FORGE_NVME_CACHE_BYTES")?,
            )?,
            oidc_issuer: crate::access_token::canonical_issuer(&required("FORGE_OIDC_ISSUER")?)
                .map_err(|_| RuntimeConfigError::Invalid {
                    name: "FORGE_OIDC_ISSUER",
                })?
                .to_owned(),
            oidc_jwks_url: required("FORGE_OIDC_JWKS_URL")?,
            oidc_audience: required("FORGE_OIDC_AUDIENCE")?,
            web_directory: PathBuf::from(required("FORGE_WEB_DIR")?),
            web_oauth_client_id: required("FORGE_WEB_OAUTH_CLIENT_ID")?,
            cluster_logout_url: lookup("FORGE_CLUSTER_LOGOUT_URL"),
            infra_identity_url: lookup("FORGE_INFRA_IDENTITY_URL")
                .filter(|value| !value.is_empty()),
            infra_ca_cert: lookup("FORGE_INFRA_CA_CERT")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
        })
    }
}

/// Invalid or incomplete Forge process configuration.
#[derive(Debug, Error)]
pub enum RuntimeConfigError {
    /// A required environment variable was absent.
    #[error("required environment variable {0} is missing")]
    Missing(&'static str),
    /// An environment variable was not a valid value of its required type.
    #[error("environment variable {name} is invalid")]
    Invalid {
        /// Variable name.
        name: &'static str,
    },
}

fn parse<T: std::str::FromStr>(name: &'static str, value: &str) -> Result<T, RuntimeConfigError> {
    value
        .parse()
        .map_err(|_| RuntimeConfigError::Invalid { name })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_runtime_configuration_is_typed_without_urls() -> Result<(), RuntimeConfigError> {
        let values = [
            ("FORGE_SOURCE_REVISION", "01cd4cff2858"),
            ("FORGE_HTTP_LISTEN_ADDR", "0.0.0.0:3000"),
            ("FORGE_GRPC_LISTEN_ADDR", "0.0.0.0:3001"),
            ("FORGE_DB_HOST", "forge-postgres-rw.forge.svc"),
            ("FORGE_DB_PORT", "5432"),
            ("FORGE_DB_NAME", "forge"),
            ("FORGE_DB_USER", "forge"),
            ("FORGE_DB_PASSWORD", "secret"),
            ("FORGE_S3_ENDPOINT", "http://c3.example"),
            ("FORGE_OBJECT_BUCKET", "forge-staging"),
            ("FORGE_OBJECT_BACKEND", "s3"),
            (
                "FORGE_CURSOR_SECRET",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            ),
            ("FORGE_S3_REGION", "us-east-1"),
            ("FORGE_S3_ACCESS_KEY", "access"),
            ("FORGE_S3_SECRET_KEY", "secret"),
            ("FORGE_CACHE_DIR", "/var/cache/forge"),
            ("FORGE_RAM_CACHE_BYTES", "67108864"),
            ("FORGE_NVME_CACHE_BYTES", "1073741824"),
            (
                "FORGE_OIDC_ISSUER",
                "https://accounts.example.test/realms/forge/",
            ),
            (
                "FORGE_OIDC_JWKS_URL",
                "http://hydra-public.auth.svc:4444/.well-known/jwks.json",
            ),
            ("FORGE_OIDC_AUDIENCE", "forge"),
            ("FORGE_WEB_DIR", "/opt/forge/web"),
            ("FORGE_WEB_OAUTH_CLIENT_ID", "cluster-forge-web"),
        ];
        let config = RuntimeConfig::from_lookup(|name| {
            values
                .iter()
                .find_map(|(key, value)| (*key == name).then(|| (*value).to_owned()))
        })?;

        assert_eq!(config.http_listen_address().to_string(), "0.0.0.0:3000");
        assert_eq!(config.grpc_listen_address().to_string(), "0.0.0.0:3001");
        assert_eq!(config.database_port, 5432);
        assert_eq!(config.ram_cache_bytes, 67_108_864);
        assert_eq!(config.nvme_cache_bytes, 1_073_741_824);
        assert_eq!(config.cache_directory, PathBuf::from("/var/cache/forge"));
        assert_eq!(
            config.oidc_issuer(),
            "https://accounts.example.test/realms/forge"
        );
        assert_eq!(config.oidc_audience, "forge");
        assert_eq!(config.web_directory, PathBuf::from("/opt/forge/web"));
        assert_eq!(config.web_oauth_client_id, "cluster-forge-web");
        Ok(())
    }

    #[test]
    fn gcs_configuration_does_not_require_s3_credentials() -> Result<(), RuntimeConfigError> {
        let config = RuntimeConfig::from_lookup(gcs_value)?;
        assert_ne!(config.history_cursor_key(), [0; 32]);
        Ok(())
    }

    fn gcs_value(name: &str) -> Option<String> {
        match name {
            "FORGE_OIDC_ISSUER" => Some("https://accounts.example.test".to_owned()),
            "FORGE_OBJECT_BACKEND" => Some("gcs".to_owned()),
            "FORGE_OBJECT_BUCKET" => Some("forge-test".to_owned()),
            "FORGE_CURSOR_SECRET" => Some("a".repeat(64)),
            name if name.starts_with("FORGE_S3_") => None,
            "FORGE_HTTP_LISTEN_ADDR" => Some("127.0.0.1:3000".to_owned()),
            "FORGE_GRPC_LISTEN_ADDR" => Some("127.0.0.1:3001".to_owned()),
            "FORGE_DB_PORT" => Some("5432".to_owned()),
            "FORGE_RAM_CACHE_BYTES" | "FORGE_NVME_CACHE_BYTES" => Some("1024".to_owned()),
            _ => Some("test".to_owned()),
        }
    }

    #[test]
    fn invalid_runtime_configuration_is_rejected() {
        for (key, value) in [
            ("FORGE_OIDC_ISSUER", "invalid"),
            ("FORGE_OBJECT_BACKEND", "unknown"),
            ("FORGE_CURSOR_SECRET", "short"),
            (
                "FORGE_CURSOR_SECRET",
                "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
            ),
        ] {
            let result = RuntimeConfig::from_lookup(|name| {
                if name == key {
                    Some(value.to_owned())
                } else {
                    gcs_value(name)
                }
            });
            assert!(matches!(result, Err(RuntimeConfigError::Invalid { name }) if name == key));
        }
        let result = RuntimeConfig::from_lookup(|name| {
            if name == "FORGE_OBJECT_BUCKET" {
                None
            } else {
                gcs_value(name)
            }
        });
        assert!(matches!(
            result,
            Err(RuntimeConfigError::Missing("FORGE_OBJECT_BUCKET"))
        ));
    }

    #[test]
    fn missing_and_malformed_values_name_only_safe_configuration() {
        assert!(matches!(
            RuntimeConfig::from_lookup(|_| None),
            Err(RuntimeConfigError::Missing("FORGE_HTTP_LISTEN_ADDR"))
        ));
        let result = RuntimeConfig::from_lookup(|name| {
            Some(if name == "FORGE_DB_PORT" { "nope" } else { "1" }.to_owned())
        });
        assert!(matches!(
            result,
            Err(RuntimeConfigError::Invalid {
                name: "FORGE_HTTP_LISTEN_ADDR",
                ..
            })
        ));
    }
}
