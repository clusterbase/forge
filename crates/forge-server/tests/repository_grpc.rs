//! Native gRPC and gRPC-Web repository creation against real `PostgreSQL`.
#[path = "support/grpc_web_stream.rs"]
mod grpc_web_stream_support;
#[path = "support/grpc_web.rs"]
mod grpc_web_support;
#[path = "support/hydra_token.rs"]
mod hydra_token_support;
#[path = "support/protected_ref_policy.rs"]
mod protected_ref_policy;
#[path = "support/protocol_listeners.rs"]
mod protocol_listener_support;
#[path = "support/repository_assertions.rs"]
mod repository_assertions;
#[path = "support/repository_branches.rs"]
mod repository_branches;
#[path = "support/repository_event_checkpoint.rs"]
mod repository_event_checkpoint;
#[path = "support/repository_grpc_web.rs"]
mod repository_grpc_web;
#[path = "support/repository_rejections.rs"]
mod repository_rejections;
mod support;
use crate::support::token::{TEST_AUDIENCE, jwks_server};
use axum as _;
use base64 as _;
use forge_core as _;
use forge_git as _;
use forge_postgres::{authorize_repository, migrate};
use forge_protocol::v1::{
    CheckRepositoryRequest, CheckRepositoryResponse, CreateRepositoryRequest,
    GetPublicationReceiptRequest, GetPublicationReceiptResponse, GetRepositoryRequest,
    IssueGitCredentialRequest, IssueGitCredentialResponse, ListRepositoriesRequest,
    PublicationRefResult, repository_service_client::RepositoryServiceClient,
};
use futures_util as _;
use getrandom as _;
use grpc_web_support::grpc_web_unary;
use hmac as _;
use moka as _;
use prometheus_client as _;
use prost::Message;
use protocol_listener_support::protocol_listeners;
use reqwest as _;
use serde_json as _;
use sha2::{Digest, Sha256};
use std::{error::Error, sync::Arc, time::Duration};
use support::TestDatabase;
use tempfile as _;
use thiserror as _;
use tokio::sync::oneshot;
use tonic::{Code, Request, metadata::MetadataValue};
use tonic_web as _;
use tracing as _;
use tracing_subscriber as _;
use url as _;
use uuid::Uuid;
const ACTOR_ID: Uuid = Uuid::from_u128(0x4000_0000_0000_0000_0000_0000_0000_0141);
const IDEMPOTENCY_KEY: Uuid = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0141);
const SECOND_IDEMPOTENCY_KEY: Uuid = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0142);
const HYDRA_SUBJECT: &str = "cluster-user-0141";
const UNAUTHORIZED_SUBJECT: &str = "cluster-user-0142";
const READ_ONLY_SUBJECT: &str = "cluster-user-0143";
const READ_ONLY_ACTOR_ID: Uuid = Uuid::from_u128(0x4000_0000_0000_0000_0000_0000_0000_0143);
const RECEIPT_ID: Uuid = Uuid::from_u128(0x7000_0000_0000_0000_0000_0000_0000_0141);
#[test]
fn native_grpc_and_grpc_web_share_repository_and_receipt_contracts()
-> Result<(), Box<dyn Error + Send + Sync>> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(repository_creation_contract())
}

async fn repository_creation_contract() -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_hydra_identity(database.client()?).await?;
    let jwks = jwks_server().await;
    let token = hydra_token(&jwks.uri())?;
    let authenticator = support::control_authenticator(&jwks.uri(), TEST_AUDIENCE)?;
    let server_database = Arc::new(database.additional_client().await?);
    let publication_database = database.additional_client().await?;
    let cache = tempfile::tempdir()?;
    let reader = Arc::new(forge_server::ObjectReader::new(cache.path(), 1_024, 4_096)?);
    let authority = support::unused_authority()?;
    let (http_listener, grpc_listener, address) = protocol_listeners().await?;
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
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
            [7; 32],
        ),
    ));

    let mut client = RepositoryServiceClient::connect(format!("http://{address}")).await?;
    let (created, another) = create_repository_fixtures(&mut client, &token).await?;
    let repository_id = created.repository_id.parse::<Uuid>()?;
    assert_repository_discovery(&mut client, &token, &another, &created).await?;
    issue_and_assert_credential(&mut client, database.client()?, repository_id, &token).await?;
    let integrity = client
        .check_repository(integrity_request(&token, repository_id)?)
        .await?
        .into_inner();
    repository_assertions::integrity_is_empty(&integrity, repository_id);
    seed_receipt(database.client()?, repository_id).await?;
    seed_read_only_access(database.client()?, repository_id).await?;
    let (unauthorized_token, read_only_token) =
        repository_assertions::prove_audit_history(&mut client, &jwks.uri(), &token, repository_id)
            .await?;
    repository_event_checkpoint::prove(
        &mut client,
        database.client()?,
        repository_id,
        address,
        &jwks.uri(),
        [&token, &unauthorized_token, &read_only_token],
    )
    .await?;
    let receipt = client
        .get_publication_receipt(receipt_request(&token, repository_id, RECEIPT_ID)?)
        .await?
        .into_inner();
    assert_receipt(&receipt, repository_id);
    assert_write_permission(database.client()?, repository_id).await?;

    repository_rejections::prove(&mut client, &jwks.uri(), &token, repository_id).await?;
    assert!(
        forge_postgres::find_hydra_actor(database.client()?, "invalid-default-new-user")
            .await?
            .is_none()
    );
    prove_grpc_web(address, &token, &created, repository_id).await?;
    prove_corrupt_receipt(database.client()?, &mut client, &token, repository_id).await?;
    repository_branches::prove(repository_branches::Contract {
        database: database.client()?,
        client: &mut client,
        address,
        token: &token,
        unauthorized_token: &unauthorized_token,
        read_only_token: &read_only_token,
        repository_id,
        publication_attempt_id: RECEIPT_ID,
    })
    .await?;

    repository_event_checkpoint::prove_shutdown(&mut client, &token, shutdown_tx, server).await?;
    database.close().await
}

async fn assert_write_permission(
    database: &tokio_postgres::Client,
    repository_id: Uuid,
) -> Result<(), tokio_postgres::Error> {
    let row = database
        .query_one(
            "SELECT permission FROM repository_permissions \
             WHERE repository_id = $1 AND actor_id = $2",
            &[&repository_id, &ACTOR_ID],
        )
        .await?;
    assert_eq!(row.try_get::<_, &str>(0)?, "write");
    Ok(())
}

async fn create_repository_fixtures(
    client: &mut RepositoryServiceClient<tonic::transport::Channel>,
    token: &str,
) -> Result<
    (
        forge_protocol::v1::CreateRepositoryResponse,
        forge_protocol::v1::CreateRepositoryResponse,
    ),
    Box<dyn Error + Send + Sync>,
> {
    let created = client
        .create_repository(request(token, "refs/heads/main")?)
        .await?
        .into_inner();
    let replayed = client
        .create_repository(request(token, "refs/heads/main")?)
        .await?
        .into_inner();
    assert_eq!(replayed, created);
    assert_eq!(created.default_ref_name, "refs/heads/main");
    assert_eq!(created.owner, "creator");
    assert_eq!(created.name, "project");
    let another = client
        .create_repository(create_request(
            token,
            SECOND_IDEMPOTENCY_KEY,
            "another",
            "refs/heads/main",
        )?)
        .await?
        .into_inner();
    Ok((created, another))
}

async fn assert_repository_discovery(
    client: &mut RepositoryServiceClient<tonic::transport::Channel>,
    token: &str,
    first: &forge_protocol::v1::CreateRepositoryResponse,
    second: &forge_protocol::v1::CreateRepositoryResponse,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let first_page = client
        .list_repositories(list_request(token, 1, "")?)
        .await?
        .into_inner();
    assert_eq!(first_page.repositories.len(), 1);
    assert!(!first_page.next_page_token.is_empty());
    repository_assertions::repository_matches_creation(&first_page.repositories[0], first);

    let second_page = client
        .list_repositories(list_request(token, 1, &first_page.next_page_token)?)
        .await?
        .into_inner();
    assert_eq!(second_page.repositories.len(), 1);
    assert!(second_page.next_page_token.is_empty());
    let listed = &second_page.repositories[0];
    repository_assertions::repository_matches_creation(listed, second);

    let default_page = client
        .list_repositories(list_request(token, 0, "")?)
        .await?
        .into_inner();
    assert_eq!(default_page.repositories.len(), 2);

    let found = client
        .get_repository(repository_request(token)?)
        .await?
        .into_inner()
        .repository
        .ok_or("GetRepository omitted its repository")?;
    assert_eq!(found, *listed);
    Ok(())
}

async fn assert_issued_credential(
    database: &tokio_postgres::Client,
    repository_id: Uuid,
    issued: &IssueGitCredentialResponse,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    assert!(!issued.token.is_empty());
    assert!(issued.expires_at_unix_seconds > 0);
    let digest: [u8; 32] = Sha256::digest(issued.token.as_bytes()).into();
    assert!(
        authorize_repository(
            database,
            repository_id,
            digest,
            forge_core::RepositoryPermission::Write,
        )
        .await?
        .is_some()
    );
    Ok(())
}

async fn issue_and_assert_credential(
    client: &mut RepositoryServiceClient<tonic::transport::Channel>,
    database: &tokio_postgres::Client,
    repository_id: Uuid,
    token: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let issued = client
        .issue_git_credential(git_credential_request(token)?)
        .await?
        .into_inner();
    assert_issued_credential(database, repository_id, &issued).await
}

async fn prove_repository_discovery_rejections(
    client: &mut RepositoryServiceClient<tonic::transport::Channel>,
    token: &str,
    unauthorized_token: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let repositories = client
        .list_repositories(list_request(unauthorized_token, 25, "")?)
        .await?
        .into_inner();
    assert!(repositories.repositories.is_empty());
    let Err(hidden_repository) = client
        .get_repository(repository_request(unauthorized_token)?)
        .await
    else {
        return Err("repository identity was exposed without read access".into());
    };
    assert_eq!(hidden_repository.code(), Code::NotFound);
    let Err(invalid_token) = client
        .list_repositories(list_request(token, 25, "not-base64!")?)
        .await
    else {
        return Err("invalid repository page token was accepted".into());
    };
    assert_eq!(invalid_token.code(), Code::InvalidArgument);
    let Err(oversized_page) = client
        .list_repositories(list_request(token, 101, "")?)
        .await
    else {
        return Err("oversized repository page was accepted".into());
    };
    assert_eq!(oversized_page.code(), Code::InvalidArgument);
    Ok(())
}

async fn prove_integrity_access(
    client: &mut RepositoryServiceClient<tonic::transport::Channel>,
    read_only_token: &str,
    unauthorized_token: &str,
    repository_id: Uuid,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let integrity = client
        .check_repository(integrity_request(read_only_token, repository_id)?)
        .await?
        .into_inner();
    repository_assertions::integrity_is_empty(&integrity, repository_id);
    let Err(denied) = client
        .check_repository(integrity_request(unauthorized_token, repository_id)?)
        .await
    else {
        return Err("repository integrity was exposed without repository access".into());
    };
    assert_eq!(denied.code(), Code::PermissionDenied);
    Ok(())
}

async fn prove_corrupt_receipt(
    database: &tokio_postgres::Client,
    client: &mut RepositoryServiceClient<tonic::transport::Channel>,
    token: &str,
    repository_id: Uuid,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    database
        .execute(
            "UPDATE publication_receipt_refs SET name = 'refs/heads/bad name' \
             WHERE repository_id = $1 AND publication_attempt_id = $2",
            &[&repository_id, &RECEIPT_ID],
        )
        .await?;
    let Err(error) = client
        .get_publication_receipt(receipt_request(token, repository_id, RECEIPT_ID)?)
        .await
    else {
        return Err("invalid stored receipt metadata was returned".into());
    };
    assert_eq!(error.code(), Code::DataLoss);
    Ok(())
}

async fn prove_grpc_web(
    address: std::net::SocketAddr,
    token: &str,
    expected: &forge_protocol::v1::CreateRepositoryResponse,
    repository_id: Uuid,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    assert_eq!(grpc_web_create(address, token).await?, *expected);
    let repositories = repository_grpc_web::list_repositories(address, token).await?;
    assert_eq!(repositories.repositories.len(), 2);
    let audit = repository_grpc_web::list_audit_events(address, token).await?;
    assert!(audit.events.len() >= 3);
    let repository = grpc_web_repository(address, token).await?;
    assert_eq!(
        repository
            .repository
            .ok_or("gRPC-Web omitted repository")?
            .name,
        "project"
    );
    let receipt = grpc_web_receipt(address, token, repository_id).await?;
    assert_receipt(&receipt, repository_id);
    let integrity = grpc_web_integrity(address, token, repository_id).await?;
    repository_assertions::integrity_is_empty(&integrity, repository_id);
    let error = grpc_web_create(address, "wrong-token")
        .await
        .err()
        .ok_or("gRPC-Web accepted an invalid credential")?;
    assert!(
        error.to_string().contains("grpc-status: 16"),
        "unexpected gRPC-Web error: {error}"
    );
    let error = repository_grpc_web::list_repositories(address, "wrong-token")
        .await
        .err()
        .ok_or("gRPC-Web repository listing accepted an invalid credential")?;
    assert!(
        error.to_string().contains("grpc-status: 16"),
        "unexpected gRPC-Web listing error: {error}"
    );
    Ok(())
}

async fn grpc_web_repository(
    address: std::net::SocketAddr,
    token: &str,
) -> Result<forge_protocol::v1::GetRepositoryResponse, Box<dyn Error + Send + Sync>> {
    let message = GetRepositoryRequest {
        owner: "creator".to_owned(),
        name: "project".to_owned(),
    }
    .encode_to_vec();
    grpc_web_unary(
        address,
        "forge.v1.RepositoryService",
        "GetRepository",
        token,
        message,
    )
    .await
}

async fn grpc_web_integrity(
    address: std::net::SocketAddr,
    token: &str,
    repository_id: Uuid,
) -> Result<CheckRepositoryResponse, Box<dyn Error + Send + Sync>> {
    let message = CheckRepositoryRequest {
        repository_id: repository_id.to_string(),
        repair_cache: false,
    }
    .encode_to_vec();
    grpc_web_unary(
        address,
        "forge.v1.RepositoryService",
        "CheckRepository",
        token,
        message,
    )
    .await
}

async fn grpc_web_receipt(
    address: std::net::SocketAddr,
    token: &str,
    repository_id: Uuid,
) -> Result<GetPublicationReceiptResponse, Box<dyn Error + Send + Sync>> {
    let message = GetPublicationReceiptRequest {
        repository_id: repository_id.to_string(),
        receipt_id: RECEIPT_ID.to_string(),
    }
    .encode_to_vec();
    grpc_web_unary(
        address,
        "forge.v1.RepositoryService",
        "GetPublicationReceipt",
        token,
        message,
    )
    .await
}

async fn grpc_web_create(
    address: std::net::SocketAddr,
    token: &str,
) -> Result<forge_protocol::v1::CreateRepositoryResponse, Box<dyn Error + Send + Sync>> {
    let message = CreateRepositoryRequest {
        idempotency_key: IDEMPOTENCY_KEY.to_string(),
        default_ref_name: "refs/heads/main".to_owned(),
        name: "project".to_owned(),
    }
    .encode_to_vec();
    grpc_web_unary(
        address,
        "forge.v1.RepositoryService",
        "CreateRepository",
        token,
        message,
    )
    .await
}

fn request(
    token: &str,
    default_ref_name: &str,
) -> Result<Request<CreateRepositoryRequest>, Box<dyn Error + Send + Sync>> {
    create_request(token, IDEMPOTENCY_KEY, "project", default_ref_name)
}

fn create_request(
    token: &str,
    idempotency_key: Uuid,
    name: &str,
    default_ref_name: &str,
) -> Result<Request<CreateRepositoryRequest>, Box<dyn Error + Send + Sync>> {
    let mut request = Request::new(CreateRepositoryRequest {
        idempotency_key: idempotency_key.to_string(),
        default_ref_name: default_ref_name.to_owned(),
        name: name.to_owned(),
    });
    request.set_timeout(Duration::from_secs(5));
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    Ok(request)
}

fn list_request(
    token: &str,
    page_size: u32,
    page_token: &str,
) -> Result<Request<ListRepositoriesRequest>, Box<dyn Error + Send + Sync>> {
    let mut request = Request::new(ListRepositoriesRequest {
        page_size,
        page_token: page_token.to_owned(),
    });
    request.set_timeout(Duration::from_secs(5));
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    Ok(request)
}

fn repository_request(
    token: &str,
) -> Result<Request<GetRepositoryRequest>, Box<dyn Error + Send + Sync>> {
    let mut request = Request::new(GetRepositoryRequest {
        owner: "creator".to_owned(),
        name: "project".to_owned(),
    });
    request.set_timeout(Duration::from_secs(5));
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    Ok(request)
}

fn git_credential_request(
    token: &str,
) -> Result<Request<IssueGitCredentialRequest>, Box<dyn Error + Send + Sync>> {
    let mut request = Request::new(IssueGitCredentialRequest {
        owner: "creator".to_owned(),
        name: "project".to_owned(),
    });
    request.set_timeout(Duration::from_secs(5));
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    Ok(request)
}

fn receipt_request(
    token: &str,
    repository_id: Uuid,
    receipt_id: Uuid,
) -> Result<Request<GetPublicationReceiptRequest>, Box<dyn Error + Send + Sync>> {
    let mut request = Request::new(GetPublicationReceiptRequest {
        repository_id: repository_id.to_string(),
        receipt_id: receipt_id.to_string(),
    });
    request.set_timeout(Duration::from_secs(5));
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    Ok(request)
}

fn integrity_request(
    token: &str,
    repository_id: Uuid,
) -> Result<Request<CheckRepositoryRequest>, Box<dyn Error + Send + Sync>> {
    let mut request = Request::new(CheckRepositoryRequest {
        repository_id: repository_id.to_string(),
        repair_cache: false,
    });
    request.set_timeout(Duration::from_secs(30));
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    Ok(request)
}

async fn seed_hydra_identity(client: &tokio_postgres::Client) -> Result<(), tokio_postgres::Error> {
    client
        .execute(
            "INSERT INTO actors (id, kind, handle) VALUES ($1, 'human', 'creator')",
            &[&ACTOR_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO hydra_identities (subject, actor_id) VALUES ($1, $2)",
            &[&HYDRA_SUBJECT, &ACTOR_ID],
        )
        .await?;
    let unauthorized_actor = Uuid::from_u128(0x4000_0000_0000_0000_0000_0000_0000_0142);
    client
        .execute(
            "INSERT INTO actors (id, kind, handle) VALUES ($1, 'human', 'outsider')",
            &[&unauthorized_actor],
        )
        .await?;
    client
        .execute(
            "INSERT INTO hydra_identities (subject, actor_id) VALUES ($1, $2)",
            &[&UNAUTHORIZED_SUBJECT, &unauthorized_actor],
        )
        .await?;
    Ok(())
}

async fn seed_receipt(
    client: &tokio_postgres::Client,
    repository_id: Uuid,
) -> Result<(), tokio_postgres::Error> {
    client
        .execute(
            "INSERT INTO publication_attempts \
             (id, repository_id, state, upload_key_prefix, command_checksum, completed_at) \
             VALUES ($1, $2, 'published', 'receipt-test/', decode(repeat('14', 32), 'hex'), \
                     CURRENT_TIMESTAMP)",
            &[&RECEIPT_ID, &repository_id],
        )
        .await?;
    client
        .execute(
            "INSERT INTO publication_generations \
             (repository_id, generation, publication_attempt_id) VALUES ($1, 1, $2)",
            &[&repository_id, &RECEIPT_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO publication_receipts \
             (repository_id, generation, publication_attempt_id, actor_id) \
             VALUES ($1, 1, $2, $3)",
            &[&repository_id, &RECEIPT_ID, &ACTOR_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO publication_receipt_refs \
             (repository_id, publication_attempt_id, name, previous_object_id, new_object_id) \
             VALUES ($1, $2, 'refs/heads/main', NULL, decode(repeat('14', 20), 'hex'))",
            &[&repository_id, &RECEIPT_ID],
        )
        .await?;
    Ok(())
}

async fn seed_read_only_access(
    client: &tokio_postgres::Client,
    repository_id: Uuid,
) -> Result<(), tokio_postgres::Error> {
    client
        .execute(
            "INSERT INTO actors (id, kind, handle) VALUES ($1, 'human', 'reader')",
            &[&READ_ONLY_ACTOR_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO hydra_identities (subject, actor_id) VALUES ($1, $2)",
            &[&READ_ONLY_SUBJECT, &READ_ONLY_ACTOR_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO repository_permissions (repository_id, actor_id, permission) \
             VALUES ($1, $2, 'read')",
            &[&repository_id, &READ_ONLY_ACTOR_ID],
        )
        .await?;
    Ok(())
}

fn assert_receipt(receipt: &GetPublicationReceiptResponse, repository_id: Uuid) {
    assert_eq!(receipt.repository_id, repository_id.to_string());
    assert_eq!(receipt.receipt_id, RECEIPT_ID.to_string());
    assert_eq!(receipt.generation, 1);
    assert_eq!(receipt.actor_id, ACTOR_ID.to_string());
    assert!(receipt.published_at_unix_seconds > 0);
    assert_eq!(
        receipt.refs,
        vec![PublicationRefResult {
            ref_name: "refs/heads/main".to_owned(),
            previous_object_id: None,
            new_object_id: Some("1414141414141414141414141414141414141414".to_owned()),
        }]
    );
}

fn hydra_token(issuer: &str) -> Result<String, Box<dyn Error + Send + Sync>> {
    hydra_token_support::hydra_token(issuer, HYDRA_SUBJECT)
}

fn hydra_token_for(
    issuer: &str,
    subject: &str,
    audience: &str,
) -> Result<String, Box<dyn Error + Send + Sync>> {
    hydra_token_support::hydra_token_for_audience(issuer, subject, audience)
}
