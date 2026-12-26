//! Public health-server behavior.

mod support;

use reqwest as _;
use std::{error::Error, io, sync::Arc, time::Duration};

use crate::support::token::{TEST_AUDIENCE, UNREACHABLE_ISSUER};
use axum as _;
use base64 as _;
use forge_core as _;
use forge_git as _;
use forge_postgres::migrate;
use forge_protocol as _;
use futures_util as _;
use getrandom as _;
use hmac as _;
use http_body_util::{BodyExt, Empty};
use hyper::{StatusCode, Uri, body::Bytes};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use moka as _;
use prometheus_client as _;
use prost as _;
use sha2 as _;
use support::TestDatabase;
use tempfile as _;
use thiserror as _;
use tokio::{net::TcpListener, sync::oneshot};
use tonic as _;
use tonic_web as _;
use tracing as _;
use tracing_subscriber as _;
use url as _;
use uuid as _;

#[test]
fn health_is_served_until_graceful_shutdown() -> Result<(), Box<dyn Error + Send + Sync>> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let mut database = TestDatabase::start(&[]).await?;
            migrate(database.client_mut()?).await?;
            let server_database = Arc::new(database.additional_client().await?);
            let publication_database = database.additional_client().await?;
            let cache = tempfile::tempdir()?;
            let reader = Arc::new(forge_server::ObjectReader::new(cache.path(), 1_024, 4_096)?);
            let authority = support::unused_authority()?;
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            let (shutdown_tx, shutdown_rx) = oneshot::channel();

            let telemetry = forge_server::Telemetry::install()?;
            let web = tempfile::tempdir()?;
            std::fs::create_dir(web.path().join("assets"))?;
            std::fs::write(web.path().join("index.html"), "<main>Forge web</main>")?;
            std::fs::write(web.path().join("assets/app.js"), "window.Forge=true")?;
            let server = tokio::spawn(forge_server::serve(
                listener,
                async move {
                    drop(shutdown_rx.await);
                },
                forge_server::ServerDependencies::new(
                    telemetry,
                    forge_server::ServerDatabases::new(server_database, publication_database),
                    authority,
                    reader,
                    support::control_authenticator(UNREACHABLE_ISSUER, TEST_AUDIENCE)?,
                    [7; 32],
                )
                .with_web_app(forge_server::WebApp::new(
                    web.path(),
                    "https://accounts.example.test",
                    "cluster-forge-web",
                    "agent-api",
                    None,
                )),
            ));

            let client: Client<_, Empty<Bytes>> =
                Client::builder(TokioExecutor::new()).build_http();
            let uri = format!("http://{address}/health").parse::<Uri>()?;
            let response = client.get(uri).await?;
            assert_eq!(response.status(), StatusCode::OK);
            let body = response.into_body().collect().await?.to_bytes();
            assert_eq!(body, "ok");

            let ready_uri = format!("http://{address}/ready").parse::<Uri>()?;
            let ready_response = client.get(ready_uri).await?;
            assert_eq!(ready_response.status(), StatusCode::OK);
            let ready_body = ready_response.into_body().collect().await?.to_bytes();
            assert_eq!(ready_body, "ready");

            let metrics_uri = format!("http://{address}/metrics").parse::<Uri>()?;
            let metrics_response = client.get(metrics_uri).await?;
            assert_eq!(metrics_response.status(), StatusCode::OK);

            assert_web_contract(&client, address).await?;

            shutdown_tx
                .send(())
                .map_err(|()| io::Error::other("server stopped before shutdown"))?;
            tokio::time::timeout(Duration::from_secs(1), server).await???;
            database.close().await
        })
}

async fn assert_web_contract(
    client: &Client<HttpConnector, Empty<Bytes>>,
    address: std::net::SocketAddr,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    for path in [
        "/",
        "/auth/callback",
        "/alice/project",
        "/alice/project/issues",
        "/alice/project/pulls",
        "/alice/project/pulls/1",
        "/alice/project/pulls/18446744073709551615",
    ] {
        let response = client
            .get(format!("http://{address}{path}").parse()?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.into_body().collect().await?.to_bytes(),
            "<main>Forge web</main>"
        );
    }
    let asset = client
        .get(format!("http://{address}/assets/app.js").parse()?)
        .await?;
    assert_eq!(asset.status(), StatusCode::OK);
    assert_eq!(
        asset.into_body().collect().await?.to_bytes(),
        "window.Forge=true"
    );
    let config = client
        .get(format!("http://{address}/app-config.json").parse()?)
        .await?;
    assert_eq!(config.status(), StatusCode::OK);
    let config_body = config.into_body().collect().await?.to_bytes();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&config_body)?,
        serde_json::json!({
            "oauthIssuer": "https://accounts.example.test",
            "oauthClientId": "cluster-forge-web",
            "oauthAudience": "agent-api",
            "clusterLogoutUrl": null
        })
    );
    let clone_url = client
        .get(format!("http://{address}/alice/project.git").parse()?)
        .await?;
    assert_eq!(clone_url.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(
        clone_url.headers()[hyper::header::LOCATION],
        "/alice/project"
    );
    for path in [
        "/not-a-route",
        "/forge.v1.Unknown/Nope",
        "/metrics/nope",
        "/some/client/route",
        "/@alice/project/source",
        "/alice/project/source",
        "/alice/project/settings",
        "/alice/project/pulls/0",
        "/alice/project/pulls/01",
        "/alice/project/pulls/not-a-number",
        "/alice/project/pulls/18446744073709551616",
        "/alice/project/pulls/1/comments",
    ] {
        let response = client
            .get(format!("http://{address}{path}").parse()?)
            .await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
    Ok(())
}
