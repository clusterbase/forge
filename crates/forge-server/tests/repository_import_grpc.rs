//! Authenticated resumable repository-import control contracts against real `PostgreSQL`.
#[path = "support/hydra_token.rs"]
mod hydra_token_support;
#[path = "support/protocol_listeners.rs"]
mod protocol_listener_support;
mod support;

use reqwest as _;
use std::{error::Error, sync::Arc, time::Duration};

use crate::support::token::{TEST_AUDIENCE, jwks_server};
use axum as _;
use base64 as _;
use forge_core::{GitObjectId, GitRefName};
use forge_git as _;
use forge_postgres::{ImportRef, import_ref_page_checksum, migrate};
use forge_protocol::v1::{
    BeginRepositoryImportRequest, GetRepositoryImportRequest, RepositoryImportRef,
    RepositoryImportState, StageRepositoryImportRefsRequest,
    repository_import_service_client::RepositoryImportServiceClient,
};
use futures_util as _;
use getrandom as _;
use hmac as _;
use http_body_util as _;
use hyper as _;
use hyper_util as _;
use moka as _;
use prometheus_client as _;
use prost as _;
use protocol_listener_support::protocol_listeners;
use serde_json as _;
use sha2 as _;
use support::TestDatabase;
use thiserror as _;
use tokio::sync::oneshot;
use tonic::{Request, metadata::MetadataValue};
use tonic_web as _;
use tracing as _;
use tracing_subscriber as _;
use url as _;
use uuid::Uuid;

const ACTOR_ID: Uuid = Uuid::from_u128(0x4100_0000_0000_0000_0000_0000_0000_0001);
const REPOSITORY_ID: Uuid = Uuid::from_u128(0x5100_0000_0000_0000_0000_0000_0000_0001);
const ATTEMPT_ID: Uuid = Uuid::from_u128(0x6100_0000_0000_0000_0000_0000_0000_0001);
const HYDRA_SUBJECT: &str = "repository-import-user";
const SNAPSHOT_CHECKSUM: [u8; 32] = [0x61; 32];

#[test]
fn authenticated_import_begin_and_status_are_idempotent() -> Result<(), Box<dyn Error + Send + Sync>>
{
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(import_begin_contract())
}

async fn import_begin_contract() -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_import_repository(database.client()?).await?;
    let jwks = jwks_server().await;
    let token = hydra_token(&jwks.uri())?;
    let authenticator = support::control_authenticator(&jwks.uri(), TEST_AUDIENCE)?;
    let server_database = Arc::new(database.additional_client().await?);
    let publication_database = database.additional_client().await?;
    let cache = tempfile::tempdir()?;
    let reader = Arc::new(forge_server::ObjectReader::new(cache.path(), 1_024, 4_096)?);
    let authority = support::unused_authority()?;
    let (http_listener, grpc_listener, address) = protocol_listeners().await?;
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let server = tokio::spawn(forge_server::serve_protocols(
        http_listener,
        grpc_listener,
        async move {
            drop(shutdown_rx.await);
        },
        forge_server::ServerDependencies::new(
            forge_server::Telemetry::install()?,
            forge_server::ServerDatabases::new(server_database, publication_database),
            authority,
            reader,
            authenticator,
            [9; 32],
        ),
    ));

    let mut client = RepositoryImportServiceClient::connect(format!("http://{address}")).await?;
    exercise_begin_and_status(&mut client, &token).await?;
    exercise_ref_staging(&mut client, &token).await?;

    drop(shutdown_tx);
    server.await??;
    database.close().await
}

async fn exercise_begin_and_status(
    client: &mut RepositoryImportServiceClient<tonic::transport::Channel>,
    token: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let started = client
        .begin_repository_import(authenticated(
            token,
            BeginRepositoryImportRequest {
                owner: "importer".to_owned(),
                name: "project".to_owned(),
                attempt_id: ATTEMPT_ID.to_string(),
                snapshot_checksum: SNAPSHOT_CHECKSUM.to_vec(),
            },
        )?)
        .await?
        .into_inner();
    assert_eq!(started.repository_id, REPOSITORY_ID.to_string());
    assert_eq!(started.attempt_id, ATTEMPT_ID.to_string());
    assert_eq!(started.state, RepositoryImportState::Active as i32);
    assert_eq!(started.snapshot_checksum, SNAPSHOT_CHECKSUM);
    assert!(started.expires_at_unix_seconds.is_some());
    assert!(started.segments.is_empty());
    assert!(started.ref_pages.is_empty());

    let replayed = client
        .begin_repository_import(authenticated(
            token,
            BeginRepositoryImportRequest {
                owner: "importer".to_owned(),
                name: "project".to_owned(),
                attempt_id: ATTEMPT_ID.to_string(),
                snapshot_checksum: SNAPSHOT_CHECKSUM.to_vec(),
            },
        )?)
        .await?
        .into_inner();
    assert_eq!(replayed, started);
    let found = client
        .get_repository_import(authenticated(
            token,
            GetRepositoryImportRequest {
                owner: "importer".to_owned(),
                name: "project".to_owned(),
                attempt_id: ATTEMPT_ID.to_string(),
            },
        )?)
        .await?
        .into_inner();
    assert_eq!(found, started);
    Ok(())
}

async fn exercise_ref_staging(
    client: &mut RepositoryImportServiceClient<tonic::transport::Channel>,
    token: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let refs = vec![
        import_ref("refs/heads/main", [0x11; 20])?,
        import_ref("refs/tags/v1", [0x22; 20])?,
    ];
    let staged = client
        .stage_repository_import_refs(authenticated(
            token,
            StageRepositoryImportRefsRequest {
                owner: "importer".to_owned(),
                name: "project".to_owned(),
                attempt_id: ATTEMPT_ID.to_string(),
                position: 0,
                checksum: import_ref_page_checksum(&refs).to_vec(),
                refs: refs
                    .iter()
                    .map(|import_ref| RepositoryImportRef {
                        ref_name: import_ref.name.as_str().to_owned(),
                        object_id: import_ref.object_id.to_string(),
                    })
                    .collect(),
            },
        )?)
        .await?
        .into_inner();
    assert_eq!(staged.position, 0);
    assert_eq!(staged.ref_count, 2);
    assert_eq!(staged.checksum, import_ref_page_checksum(&refs));
    let progressed = client
        .get_repository_import(authenticated(
            token,
            GetRepositoryImportRequest {
                owner: "importer".to_owned(),
                name: "project".to_owned(),
                attempt_id: ATTEMPT_ID.to_string(),
            },
        )?)
        .await?
        .into_inner();
    assert_eq!(progressed.ref_pages, vec![staged]);
    Ok(())
}

fn import_ref(name: &str, id: [u8; 20]) -> Result<ImportRef, Box<dyn Error + Send + Sync>> {
    Ok(ImportRef {
        name: GitRefName::new(name.to_owned())?,
        object_id: GitObjectId::from_sha1(id),
    })
}

fn authenticated<T>(token: &str, message: T) -> Result<Request<T>, Box<dyn Error + Send + Sync>> {
    let mut request = Request::new(message);
    request.set_timeout(Duration::from_secs(5));
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    Ok(request)
}

async fn seed_import_repository(
    client: &tokio_postgres::Client,
) -> Result<(), tokio_postgres::Error> {
    client
        .execute(
            "INSERT INTO actors (id, kind, handle) VALUES ($1, 'human', 'importer')",
            &[&ACTOR_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO hydra_identities (subject, actor_id) VALUES ($1, $2)",
            &[&HYDRA_SUBJECT, &ACTOR_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO repositories (id, object_format, owner_actor_id, name, default_ref_name) \
             VALUES ($1, 'sha1', $2, 'project', 'refs/heads/main')",
            &[&REPOSITORY_ID, &ACTOR_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO repository_permissions (repository_id, actor_id, permission) \
             VALUES ($1, $2, 'write')",
            &[&REPOSITORY_ID, &ACTOR_ID],
        )
        .await?;
    Ok(())
}

fn hydra_token(issuer: &str) -> Result<String, Box<dyn Error + Send + Sync>> {
    hydra_token_support::hydra_token(issuer, HYDRA_SUBJECT)
}
