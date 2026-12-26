use std::path::{Path, PathBuf};

use axum::{
    body::Body,
    http::{HeaderValue, StatusCode, Uri, header},
    response::{IntoResponse, Redirect, Response},
};
use forge_core::{ActorHandle, RepositoryName};

const MAX_ASSET_BYTES: u64 = 8 * 1024 * 1024;

/// Public configuration and immutable production assets for the Forge browser app.
#[derive(Clone)]
pub struct WebApp {
    directory: PathBuf,
    config: WebConfig,
}

#[derive(Clone)]
struct WebConfig {
    oauth_issuer: String,
    oauth_client_id: String,
    oauth_audience: String,
    cluster_logout_url: Option<String>,
}

impl WebApp {
    /// Creates a browser app rooted at one production Vite output directory.
    #[must_use]
    pub fn new(
        directory: impl Into<PathBuf>,
        oauth_issuer: impl Into<String>,
        oauth_client_id: impl Into<String>,
        oauth_audience: impl Into<String>,
        cluster_logout_url: Option<&str>,
    ) -> Self {
        Self {
            directory: directory.into(),
            config: WebConfig {
                oauth_issuer: oauth_issuer.into(),
                oauth_client_id: oauth_client_id.into(),
                oauth_audience: oauth_audience.into(),
                cluster_logout_url: cluster_logout_url.map(str::to_owned),
            },
        }
    }

    pub(crate) fn config_response(&self) -> Response {
        serde_json::to_vec(&serde_json::json!({
            "oauthIssuer": self.config.oauth_issuer,
            "oauthClientId": self.config.oauth_client_id,
            "oauthAudience": self.config.oauth_audience,
            "clusterLogoutUrl": self.config.cluster_logout_url,
        }))
        .map_or_else(
            |_| StatusCode::INTERNAL_SERVER_ERROR.into_response(),
            |body| {
                web_response(
                    StatusCode::OK,
                    "application/json; charset=utf-8",
                    "no-store",
                    body,
                    &self.config.oauth_issuer,
                )
            },
        )
    }

    pub(crate) async fn response(&self, uri: &Uri) -> Response {
        let path = uri.path();
        if let Some(asset) = path.strip_prefix("/assets/") {
            return self.asset_response(asset).await;
        }
        if let Some(destination) = clone_url_redirect(path) {
            return Redirect::permanent(&destination).into_response();
        }
        if !browser_route(path) {
            return StatusCode::NOT_FOUND.into_response();
        }
        self.file_response(
            &self.directory.join("index.html"),
            "text/html; charset=utf-8",
            "no-cache",
        )
        .await
    }

    async fn asset_response(&self, asset: &str) -> Response {
        if !safe_asset_path(asset) {
            return StatusCode::NOT_FOUND.into_response();
        }
        self.file_response(
            &self.directory.join("assets").join(asset),
            content_type(Path::new(asset)),
            "public, max-age=31536000, immutable",
        )
        .await
    }

    async fn file_response(
        &self,
        path: &Path,
        content_type: &'static str,
        cache: &'static str,
    ) -> Response {
        let metadata = match tokio::fs::metadata(path).await {
            Ok(metadata) if metadata.is_file() && metadata.len() <= MAX_ASSET_BYTES => metadata,
            _ => return StatusCode::NOT_FOUND.into_response(),
        };
        let body = match tokio::fs::read(path).await {
            Ok(body) if body.len() as u64 == metadata.len() => body,
            _ => return StatusCode::NOT_FOUND.into_response(),
        };
        web_response(
            StatusCode::OK,
            content_type,
            cache,
            body,
            &self.config.oauth_issuer,
        )
    }
}

fn web_response(
    status: StatusCode,
    content_type: &'static str,
    cache: &'static str,
    body: Vec<u8>,
    oauth_issuer: &str,
) -> Response {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    headers.insert("x-frame-options", HeaderValue::from_static("DENY"));
    if let Ok(issuer) = url::Url::parse(oauth_issuer) {
        let policy = format!(
            // The diff viewer positions rows and colours tokens with style attributes;
            // style elements and every script source stay restricted to this origin.
            "default-src 'self'; connect-src 'self' {}; img-src 'self' data:; style-src 'self'; style-src-attr 'unsafe-inline'; script-src 'self'; base-uri 'none'; frame-ancestors 'none'",
            issuer.origin().ascii_serialization()
        );
        if let Ok(value) = HeaderValue::from_str(&policy) {
            headers.insert(header::CONTENT_SECURITY_POLICY, value);
        }
    }
    response
}

fn safe_asset_path(path: &str) -> bool {
    !path.is_empty()
        && path.split('/').all(|component| {
            !component.is_empty()
                && component != "."
                && component != ".."
                && component
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        })
}

fn browser_route(path: &str) -> bool {
    if path == "/" || path == "/auth/callback" {
        return true;
    }
    let Some(path) = path.strip_prefix('/') else {
        return false;
    };
    let mut segments = path.split('/');
    let Some(owner) = segments.next() else {
        return false;
    };
    let Some(repository) = segments.next() else {
        return false;
    };
    let section = segments.next();
    let number = segments.next();
    if segments.next().is_some() || !valid_repository_identity(owner, repository) {
        return false;
    }
    match (section, number) {
        (None | Some("issues" | "pulls"), None) => true,
        (Some("pulls"), Some(number)) => {
            number.len() <= 20
                && !number.starts_with('0')
                && number.bytes().all(|byte| byte.is_ascii_digit())
                && number.parse::<u64>().is_ok()
        }
        _ => false,
    }
}

fn clone_url_redirect(path: &str) -> Option<String> {
    let (owner, repository, section) = repository_route(path)?;
    let repository = repository.strip_suffix(".git")?;
    (section.is_none() && valid_repository_identity(owner, repository))
        .then(|| format!("/{owner}/{repository}"))
}

fn repository_route(path: &str) -> Option<(&str, &str, Option<&str>)> {
    let mut segments = path.strip_prefix('/')?.split('/');
    let owner = segments.next()?;
    let repository = segments.next()?;
    let section = segments.next();
    segments
        .next()
        .is_none()
        .then_some((owner, repository, section))
}

fn valid_repository_identity(owner: &str, repository: &str) -> bool {
    ActorHandle::new(owner.to_owned()).is_ok() && RepositoryName::new(repository.to_owned()).is_ok()
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|extension| extension.to_str()) {
        Some("css") => "text/css; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("woff2") => "font/woff2",
        _ => "application/octet-stream",
    }
}
