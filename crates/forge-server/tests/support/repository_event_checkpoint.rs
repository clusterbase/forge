use std::{error::Error, net::SocketAddr};

use crate::support::token::{TEST_AUDIENCE, TokenOptions, mint};
use forge_protocol::v1::{
    GetRepositoryEventCheckpointRequest, WatchRepositoryEventsRequest,
    repository_service_client::RepositoryServiceClient,
};
use tokio::{sync::oneshot, task::JoinHandle};
use tonic::{Code, Request, Streaming, metadata::MetadataValue};
use uuid::Uuid;

use super::{ACTOR_ID, READ_ONLY_ACTOR_ID, repository_grpc_web};

pub(crate) async fn prove(
    client: &mut RepositoryServiceClient<tonic::transport::Channel>,
    database: &tokio_postgres::Client,
    repository_id: Uuid,
    address: SocketAddr,
    issuer: &str,
    tokens: [&str; 3],
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let [token, unauthorized_token, read_only_token] = tokens;
    let checkpoint = client
        .get_repository_event_checkpoint(request(token)?)
        .await?
        .into_inner();
    assert!(!checkpoint.cursor.is_empty());
    let unchanged = client
        .get_repository_event_checkpoint(request(token)?)
        .await?
        .into_inner();
    assert_eq!(unchanged, checkpoint);
    database
        .execute(
            "INSERT INTO repository_audit_events \
             (repository_id, actor_id, operation, outcome, target) \
             VALUES ($1, $2, 'issue.comment.create', 'accepted', 'checkpoint')",
            &[&repository_id, &ACTOR_ID],
        )
        .await?;
    let advanced = client
        .get_repository_event_checkpoint(request(read_only_token)?)
        .await?
        .into_inner();
    assert_ne!(advanced, checkpoint);
    let denied = client
        .get_repository_event_checkpoint(request(unauthorized_token)?)
        .await
        .err()
        .ok_or("unreadable repository checkpoint was exposed")?;
    assert_eq!(denied.code(), Code::NotFound);
    assert_eq!(
        repository_grpc_web::event_checkpoint(address, token).await?,
        advanced
    );
    prove_stream(
        client,
        database,
        repository_id,
        address,
        token,
        &advanced.cursor,
    )
    .await?;
    prove_deadlines(client, issuer, token).await?;
    prove_revocation(client, database, repository_id, read_only_token).await
}

async fn prove_deadlines(
    client: &mut RepositoryServiceClient<tonic::transport::Channel>,
    issuer: &str,
    token: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut deadline_request = watch_request(token, "")?;
    deadline_request.set_timeout(std::time::Duration::from_millis(250));
    let mut deadline_stream = client
        .watch_repository_events(deadline_request)
        .await?
        .into_inner();
    deadline_stream
        .message()
        .await?
        .ok_or("deadline stream omitted checkpoint")?;
    let deadline = deadline_stream
        .message()
        .await
        .err()
        .ok_or("stream outlived its requested deadline")?;
    assert_eq!(deadline.code(), Code::DeadlineExceeded);

    let mut options = TokenOptions::defaults(issuer, super::HYDRA_SUBJECT);
    options.aud = Some(TEST_AUDIENCE);
    options.ttl_secs = 2;
    let expiring_token = mint(&options)?;
    let mut expiring = open_stream(client, &expiring_token, "").await?;
    expiring
        .message()
        .await?
        .ok_or("expiring stream omitted checkpoint")?;
    let expired = tokio::time::timeout(std::time::Duration::from_secs(3), expiring.message())
        .await?
        .err()
        .ok_or("stream outlived its access token")?;
    assert_eq!(expired.code(), Code::DeadlineExceeded);
    Ok(())
}

pub(crate) async fn prove_shutdown(
    client: &mut RepositoryServiceClient<tonic::transport::Channel>,
    token: &str,
    shutdown: oneshot::Sender<()>,
    server: JoinHandle<Result<(), std::io::Error>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut stream = open_stream(client, token, "").await?;
    stream
        .message()
        .await?
        .ok_or("shutdown stream omitted checkpoint")?;
    let _shutdown_result = shutdown.send(());
    tokio::time::timeout(std::time::Duration::from_secs(3), server).await???;
    assert!(stream.message().await?.is_none());
    Ok(())
}

async fn prove_revocation(
    client: &mut RepositoryServiceClient<tonic::transport::Channel>,
    database: &tokio_postgres::Client,
    repository_id: Uuid,
    token: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut stream = client
        .watch_repository_events(watch_request(token, "")?)
        .await?
        .into_inner();
    stream
        .message()
        .await?
        .ok_or("revocation stream omitted checkpoint")?;
    database
        .execute(
            "DELETE FROM repository_permissions WHERE repository_id = $1 AND actor_id = $2",
            &[&repository_id, &READ_ONLY_ACTOR_ID],
        )
        .await?;
    insert_event(database, repository_id, "issue.comment.create").await?;
    let denied = tokio::time::timeout(std::time::Duration::from_secs(3), stream.message())
        .await?
        .err()
        .ok_or("revoked stream remained authorized")?;
    assert_eq!(denied.code(), Code::NotFound);
    database
        .execute(
            "INSERT INTO repository_permissions (repository_id, actor_id, permission) \
             VALUES ($1, $2, 'read')",
            &[&repository_id, &READ_ONLY_ACTOR_ID],
        )
        .await?;
    Ok(())
}

async fn prove_stream(
    client: &mut RepositoryServiceClient<tonic::transport::Channel>,
    database: &tokio_postgres::Client,
    repository_id: Uuid,
    address: SocketAddr,
    token: &str,
    current_cursor: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut stream = client
        .watch_repository_events(watch_request(token, "")?)
        .await?
        .into_inner();
    let initial = stream.message().await?.ok_or("stream omitted checkpoint")?;
    assert_eq!(initial.cursor, current_cursor);
    assert!(initial.event.is_none());
    insert_event(database, repository_id, "issue.create").await?;
    let event = tokio::time::timeout(std::time::Duration::from_secs(3), stream.message())
        .await??
        .ok_or("stream omitted durable event")?;
    assert_eq!(
        event.event.as_ref().map(|event| event.operation.as_str()),
        Some("issue.create")
    );
    let resume_cursor = event.cursor;
    drop(stream);

    insert_event(database, repository_id, "change.review.create").await?;
    insert_event(database, repository_id, "protected.ref.set").await?;
    let mut resumed = client
        .watch_repository_events(watch_request(token, &resume_cursor)?)
        .await?
        .into_inner();
    let resumed_initial = resumed
        .message()
        .await?
        .ok_or("resumed stream omitted checkpoint")?;
    assert_eq!(resumed_initial.cursor, resume_cursor);
    assert!(resumed_initial.event.is_none());
    let first = resumed
        .message()
        .await?
        .ok_or("resume omitted first event")?;
    let second = resumed
        .message()
        .await?
        .ok_or("resume omitted second event")?;
    let expected_operations = [
        Some("change.review.create".to_owned()),
        Some("protected.ref.set".to_owned()),
    ];
    assert_eq!(
        [first, second].map(|item| item.event.map(|event| event.operation)),
        expected_operations
    );
    let web_items = repository_grpc_web::watch_events(address, token, &resume_cursor, 3).await?;
    assert_eq!(web_items[0].cursor, resume_cursor);
    assert!(web_items[0].event.is_none());
    assert_eq!(
        [web_items[1].clone(), web_items[2].clone()]
            .map(|item| item.event.map(|event| event.operation)),
        [
            Some("change.review.create".to_owned()),
            Some("protected.ref.set".to_owned())
        ]
    );
    assert_eq!(
        repository_grpc_web::watch_status(address, token, "invalid-cursor").await?,
        Code::InvalidArgument as u16
    );
    Ok(())
}

async fn open_stream(
    client: &mut RepositoryServiceClient<tonic::transport::Channel>,
    token: &str,
    cursor: &str,
) -> Result<Streaming<forge_protocol::v1::WatchRepositoryEventsResponse>, tonic::Status> {
    client
        .watch_repository_events(watch_request(token, cursor).map_err(|error| {
            tonic::Status::invalid_argument(format!("event stream request is invalid: {error}"))
        })?)
        .await
        .map(tonic::Response::into_inner)
}

async fn insert_event(
    database: &tokio_postgres::Client,
    repository_id: Uuid,
    operation: &str,
) -> Result<(), tokio_postgres::Error> {
    database
        .execute(
            "INSERT INTO repository_audit_events \
             (repository_id, actor_id, operation, outcome, target) \
             VALUES ($1, $2, $3, 'accepted', 'stream-test')",
            &[&repository_id, &ACTOR_ID, &operation],
        )
        .await?;
    Ok(())
}

fn request(
    token: &str,
) -> Result<Request<GetRepositoryEventCheckpointRequest>, Box<dyn Error + Send + Sync>> {
    let mut request = Request::new(GetRepositoryEventCheckpointRequest {
        owner: "creator".to_owned(),
        name: "project".to_owned(),
    });
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    Ok(request)
}

fn watch_request(
    token: &str,
    cursor: &str,
) -> Result<Request<WatchRepositoryEventsRequest>, Box<dyn Error + Send + Sync>> {
    let mut request = Request::new(WatchRepositoryEventsRequest {
        owner: "creator".to_owned(),
        name: "project".to_owned(),
        cursor: cursor.to_owned(),
    });
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    Ok(request)
}
