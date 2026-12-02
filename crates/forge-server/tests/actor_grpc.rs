//! Authenticated actor-handle contract against real `PostgreSQL`.

#[path = "support/authenticated.rs"]
mod authenticated_support;
#[path = "support/hydra_token.rs"]
mod hydra_token_support;
mod support;

use reqwest as _;
use std::{error::Error, sync::Arc};

use crate::support::token::{TEST_AUDIENCE, TEST_CLIENT_ID, jwks_server};
use axum as _;
use base64 as _;
use forge_core as _;
use forge_git as _;
use forge_postgres::migrate;
use forge_protocol::v1::{
    CreateRepositoryRequest, GetRepositoryRequest, ListRepositoriesRequest, SetActorHandleRequest,
    actor_service_client::ActorServiceClient, repository_service_client::RepositoryServiceClient,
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
use serde_json as _;
use sha2 as _;
use tempfile as _;
use thiserror as _;
use tokio::{net::TcpListener, sync::oneshot};
use tonic::Code;
use tonic_web as _;
use tracing as _;
use tracing_subscriber as _;
use url as _;
use uuid::Uuid;

use authenticated_support::authenticated;
use hydra_token_support::hydra_token;

const SUBJECT: &str = "cluster-user-actor-handle";
const SECOND_SUBJECT: &str = "cluster-user-actor-handle-2";

#[test]
fn authenticated_user_claims_and_renames_a_handle() -> Result<(), Box<dyn Error + Send + Sync>> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(actor_handle_contract())
}

async fn actor_handle_contract() -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut database = support::TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    let mut first = database.additional_client().await?;
    let mut second = database.additional_client().await?;
    let (one, two) = tokio::try_join!(
        forge_postgres::ensure_publish_actor(&mut first, "concurrent-publisher"),
        forge_postgres::ensure_publish_actor(&mut second, "concurrent-publisher")
    )?;
    assert_eq!(one, two);
    drop((first, second));
    let jwks = jwks_server().await;
    let authenticator = support::control_authenticator(&jwks.uri(), TEST_AUDIENCE)?;
    let cache = tempfile::tempdir()?;
    let dependencies = forge_server::ServerDependencies::new(
        forge_server::Telemetry::install()?,
        forge_server::ServerDatabases::new(
            Arc::new(database.additional_client().await?),
            database.additional_client().await?,
        ),
        support::unused_authority()?,
        Arc::new(forge_server::ObjectReader::new(cache.path(), 1_024, 4_096)?),
        authenticator,
        [7; 32],
    );
    let http = TcpListener::bind("127.0.0.1:0").await?;
    let grpc = TcpListener::bind("127.0.0.1:0").await?;
    let address = grpc.local_addr()?;
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let server = tokio::spawn(forge_server::serve_protocols(
        http,
        grpc,
        async move { drop(shutdown_rx.await) },
        dependencies,
    ));

    prove_actor_handle_contract(address, &jwks.uri()).await?;

    let _shutdown_result = shutdown_tx.send(());
    server.await??;
    database.close().await
}

async fn prove_actor_handle_contract(
    address: std::net::SocketAddr,
    issuer: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let endpoint = format!("http://{address}");
    let mut actors = ActorServiceClient::connect(endpoint.clone()).await?;
    let mut repositories = RepositoryServiceClient::connect(endpoint).await?;
    assert_empty_subject_is_rejected(&mut actors, issuer).await?;
    assert_client_credentials_are_rejected(&mut actors, issuer).await?;
    let access_token = hydra_token(issuer, SUBJECT)?;
    assert_browser_setup(&mut repositories, &access_token).await?;
    let create = CreateRepositoryRequest {
        idempotency_key: Uuid::new_v4().to_string(),
        default_ref_name: "refs/heads/main".to_owned(),
        name: "project".to_owned(),
    };
    let first = repositories
        .create_repository(authenticated(&access_token, create.clone())?)
        .await?
        .into_inner();
    assert!(first.owner.starts_with("user-"));
    let retry = repositories
        .create_repository(authenticated(&access_token, create.clone())?)
        .await?
        .into_inner();
    assert_eq!(first, retry);
    let Err(reserved) = actors
        .set_handle(authenticated(
            &access_token,
            SetActorHandleRequest {
                handle: "metrics".to_owned(),
            },
        )?)
        .await
    else {
        return Err("a reserved server path was accepted as an actor handle".into());
    };
    assert_eq!(reserved.code(), Code::InvalidArgument);
    let claimed = actors
        .set_handle(authenticated(
            &access_token,
            SetActorHandleRequest {
                handle: "pete".to_owned(),
            },
        )?)
        .await?
        .into_inner()
        .actor
        .ok_or("SetHandle omitted the actor")?;

    let created = repositories
        .create_repository(authenticated(&access_token, create)?)
        .await?
        .into_inner();
    assert_eq!(created.owner, "pete");
    assert_eq!(created.repository_id, first.repository_id);

    let renamed = actors
        .set_handle(authenticated(
            &access_token,
            SetActorHandleRequest {
                handle: "peteskiis".to_owned(),
            },
        )?)
        .await?
        .into_inner()
        .actor
        .ok_or("SetHandle omitted the actor")?;
    assert_eq!(renamed.actor_id, claimed.actor_id);
    assert_eq!(renamed.handle, "peteskiis");
    repositories
        .get_repository(authenticated(
            &access_token,
            GetRepositoryRequest {
                owner: "peteskiis".to_owned(),
                name: "project".to_owned(),
            },
        )?)
        .await?;

    assert_original_path(&mut repositories, &mut actors, issuer, &access_token, first).await?;
    assert_taken_handle_is_rejected(&mut actors, issuer).await
}

async fn assert_browser_setup(
    repositories: &mut RepositoryServiceClient<tonic::transport::Channel>,
    access_token: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let Err(setup) = repositories
        .list_repositories(authenticated(
            access_token,
            ListRepositoriesRequest::default(),
        )?)
        .await
    else {
        return Err("first visit omitted handle setup".into());
    };
    assert_eq!(setup.code(), Code::FailedPrecondition);
    let browser_message: String = serde_json::from_str(include_str!(
        "../../../apps/forge/src/api/handle-required.json"
    ))?;
    assert_eq!(setup.message(), browser_message);
    Ok(())
}

async fn assert_taken_handle_is_rejected(
    actors: &mut ActorServiceClient<tonic::transport::Channel>,
    issuer: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let second_token = hydra_token(issuer, SECOND_SUBJECT)?;
    let Err(collision) = actors
        .set_handle(authenticated(
            &second_token,
            SetActorHandleRequest {
                handle: "peteskiis".to_owned(),
            },
        )?)
        .await
    else {
        return Err("a duplicate actor handle was accepted".into());
    };
    assert_eq!(collision.code(), Code::AlreadyExists);
    Ok(())
}

async fn assert_client_credentials_are_rejected(
    actors: &mut ActorServiceClient<tonic::transport::Channel>,
    issuer: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let access_token = hydra_token(issuer, TEST_CLIENT_ID)?;
    let Err(error) = actors
        .set_handle(authenticated(
            &access_token,
            SetActorHandleRequest {
                handle: "service-token".to_owned(),
            },
        )?)
        .await
    else {
        return Err("a client_credentials token claimed a human handle".into());
    };
    assert_eq!(error.code(), Code::Unauthenticated);
    Ok(())
}

async fn assert_empty_subject_is_rejected(
    actors: &mut ActorServiceClient<tonic::transport::Channel>,
    issuer: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let access_token = hydra_token(issuer, "")?;
    let Err(error) = actors
        .set_handle(authenticated(
            &access_token,
            SetActorHandleRequest {
                handle: "empty-subject".to_owned(),
            },
        )?)
        .await
    else {
        return Err("an empty Hydra subject claimed a handle".into());
    };
    assert_eq!(error.code(), Code::Unauthenticated);
    Ok(())
}

async fn assert_original_path(
    repositories: &mut RepositoryServiceClient<tonic::transport::Channel>,
    actors: &mut ActorServiceClient<tonic::transport::Channel>,
    issuer: &str,
    access_token: &str,
    first: forge_protocol::v1::CreateRepositoryResponse,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let original = repositories
        .get_repository(authenticated(
            access_token,
            GetRepositoryRequest {
                owner: first.owner.clone(),
                name: "project".to_owned(),
            },
        )?)
        .await?
        .into_inner()
        .repository
        .ok_or("original remote became unreachable")?;
    assert_eq!(original.repository_id, first.repository_id);
    let other = hydra_token(issuer, SECOND_SUBJECT)?;
    let Err(taken) = actors
        .set_handle(authenticated(
            &other,
            SetActorHandleRequest {
                handle: first.owner,
            },
        )?)
        .await
    else {
        return Err("another user claimed a published remote".into());
    };
    assert_eq!(taken.code(), Code::AlreadyExists);
    Ok(())
}
