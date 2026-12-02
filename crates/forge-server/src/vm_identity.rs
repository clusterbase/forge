use std::{error::Error, path::Path, time::Duration};

use crate::access_token::VerifiedIdentity;
use tonic::Status;
use url::Url;

pub(super) fn is_forge_machine(context: &VerifiedIdentity) -> bool {
    !context.subject.is_empty()
        && context.client_id.as_deref() == Some(context.subject.as_str())
        && context.scopes().is_ok_and(|scopes| scopes == ["forge"])
}

#[derive(Clone)]
pub(super) struct VmIdentityResolver {
    client: reqwest::Client,
    endpoint: Url,
}

impl VmIdentityResolver {
    pub(super) fn new(
        endpoint: &str,
        ca_cert: Option<&Path>,
    ) -> Result<Self, Box<dyn Error + Send + Sync>> {
        let (client, endpoint) = trusted_endpoint(endpoint, ca_cert, false)?;
        Ok(Self { client, endpoint })
    }

    pub(super) async fn resolve(&self, token: &str) -> Result<(String, uuid::Uuid), Status> {
        let mut response = self
            .client
            .get(self.endpoint.clone())
            .bearer_auth(token)
            .send()
            .await
            .map_err(|_| unavailable())?;
        if matches!(response.status().as_u16(), 401 | 403 | 404) {
            return Err(Status::unauthenticated("invalid Forge VM credential"));
        }
        if !response.status().is_success() {
            return Err(unavailable());
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| unavailable())? {
            if body.len().saturating_add(chunk.len()) > 4096 {
                return Err(unavailable());
            }
            body.extend_from_slice(&chunk);
        }
        let value: serde_json::Value = serde_json::from_slice(&body).map_err(|_| unavailable())?;
        let subject = value
            .get("subject")
            .and_then(serde_json::Value::as_str)
            .filter(|subject| !subject.is_empty() && subject.len() <= 255)
            .ok_or_else(unavailable)?;
        let organization = value
            .get("organization_id")
            .and_then(serde_json::Value::as_str)
            .and_then(|raw| uuid::Uuid::parse_str(raw).ok())
            .filter(|id| !id.is_nil())
            .ok_or_else(unavailable)?;
        Ok((subject.to_owned(), organization))
    }
}

pub(super) fn trusted_endpoint(
    endpoint: &str,
    ca_cert: Option<&Path>,
    allow_cluster_service: bool,
) -> Result<(reqwest::Client, Url), Box<dyn Error + Send + Sync>> {
    let endpoint = Url::parse(endpoint)?;
    let internal = allow_cluster_service
        && endpoint.scheme() == "http"
        && endpoint
            .host_str()
            .is_some_and(|host| host.ends_with(".svc.cluster.local"));
    if (!internal && endpoint.scheme() != "https")
        || endpoint.host_str().is_none()
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || endpoint.query().is_some()
        || endpoint.fragment().is_some()
    {
        return Err(std::io::Error::other("invalid identity service endpoint").into());
    }
    let mut client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy();
    if let Some(path) = ca_cert {
        client =
            client.add_root_certificate(reqwest::Certificate::from_pem(&std::fs::read(path)?)?);
    }
    Ok((client.build()?, endpoint))
}

fn unavailable() -> Status {
    Status::unavailable("Infra VM identity is unavailable")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_exact_forge_machine_scope_can_resolve_a_vm_owner()
    -> Result<(), Box<dyn Error + Send + Sync>> {
        let context: VerifiedIdentity = serde_json::from_value(serde_json::json!({
            "sub": "machine", "client_id": "machine", "exp": 9_999_999_999_u64, "scope": "forge"
        }))?;
        assert!(is_forge_machine(&context));
        for claims in [
            serde_json::json!({"sub":"machine","client_id":"machine","exp":9_999_999_999_u64,"scope":"forge ccp"}),
            serde_json::json!({"sub":"human","client_id":"machine","exp":9_999_999_999_u64,"scope":"forge"}),
        ] {
            let context = serde_json::from_value(claims)?;
            assert!(!is_forge_machine(&context));
        }
        Ok(())
    }

    #[test]
    fn configured_resolver_requires_tls_and_rejects_url_credentials()
    -> Result<(), Box<dyn Error + Send + Sync>> {
        VmIdentityResolver::new("https://infra.example.test/identity", None)?;
        assert!(VmIdentityResolver::new("http://infra.example.test/identity", None).is_err());
        assert!(
            VmIdentityResolver::new("https://secret@infra.example.test/identity", None).is_err()
        );
        Ok(())
    }

    #[test]
    fn resolver_bounds_and_classifies_authenticated_responses()
    -> Result<(), Box<dyn Error + Send + Sync>> {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?
            .block_on(resolver_response_contract())
    }

    async fn resolver_response_contract() -> Result<(), Box<dyn Error + Send + Sync>> {
        use axum::http::{HeaderMap, StatusCode};
        use axum::{Router, routing::get};
        let app = Router::new()
            .route(
                "/ok",
                get(|headers: HeaderMap| async move {
                    assert_eq!(
                        headers
                            .get("authorization")
                            .and_then(|value| value.to_str().ok()),
                        Some("Bearer test-machine")
                    );
                    "{\"subject\":\"creator\",\"organization_id\":\"00000000-0000-0000-0000-000000000001\"}"
                }),
            )
            .route("/denied", get(|| async { StatusCode::UNAUTHORIZED }))
            .route(
                "/unavailable",
                get(|| async { StatusCode::SERVICE_UNAVAILABLE }),
            )
            .route("/oversized", get(|| async { "x".repeat(4097) }))
            .route(
                "/redirect",
                get(|| async { axum::response::Redirect::temporary("/ok") }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let mut resolver = VmIdentityResolver::new("https://infra.example.test/identity", None)?;
        resolver.endpoint = Url::parse(&format!("http://{address}/ok"))?;
        assert_eq!(
            resolver.resolve("test-machine").await?,
            ("creator".to_owned(), uuid::Uuid::from_u128(1))
        );
        for (path, code) in [
            ("denied", tonic::Code::Unauthenticated),
            ("unavailable", tonic::Code::Unavailable),
            ("oversized", tonic::Code::Unavailable),
            ("redirect", tonic::Code::Unavailable),
        ] {
            resolver.endpoint.set_path(path);
            let Err(error) = resolver.resolve("test-machine").await else {
                return Err("invalid response was accepted".into());
            };
            assert_eq!(error.code(), code);
            assert!(!error.message().contains("test-machine"));
        }
        server.abort();
        Ok(())
    }
}
