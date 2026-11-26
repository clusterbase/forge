//! Native gRPC and gRPC-Web issue contracts against real `PostgreSQL`.

#[path = "support/authenticated.rs"]
mod authenticated_support;
#[path = "support/grpc_web.rs"]
mod grpc_web_support;
#[path = "support/hydra_token.rs"]
mod hydra_token_support;
#[path = "support/protocol_listeners.rs"]
mod protocol_listener_support;
mod support;

use reqwest as _;
use std::{error::Error, net::SocketAddr, sync::Arc};

use crate::support::token::{TEST_AUDIENCE, jwks_server};
use axum as _;
use base64 as _;
use forge_core as _;
use forge_git as _;
use forge_postgres::migrate;
use forge_protocol::v1::{
    CreateIssueCommentRequest, CreateIssueRequest, GetIssueRequest, IssueState, IssueStateFilter,
    ListIssueCommentsRequest, ListIssuesRequest, SetIssueStateRequest,
    issue_service_client::IssueServiceClient,
};
use futures_util as _;
use getrandom as _;
use grpc_web_support::grpc_web_unary;
use hmac as _;
use http_body_util as _;
use hyper as _;
use hyper_util as _;
use moka as _;
use prometheus_client as _;
use prost::Message;
use serde_json as _;
use sha2 as _;
use tempfile as _;
use thiserror as _;
use tokio::sync::oneshot;
use tonic::{Code, Request};
use tonic_web as _;
use tracing as _;
use tracing_subscriber as _;
use url as _;
use uuid::Uuid;

use authenticated_support::authenticated;
use hydra_token_support::hydra_token;
use protocol_listener_support::protocol_listeners;
use support::TestDatabase;

const ACTOR_ID: Uuid = Uuid::from_u128(0x4000_0000_0000_0000_0000_0000_0000_0221);
const READER_ID: Uuid = Uuid::from_u128(0x4000_0000_0000_0000_0000_0000_0000_0222);
const REPOSITORY_ID: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0221);
const IDEMPOTENCY_KEY: Uuid = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0221);
const COMMENT_KEY: Uuid = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0222);
const SECOND_COMMENT_KEY: Uuid = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0223);
const CLOSE_KEY: Uuid = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0224);
const REOPEN_KEY: Uuid = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0225);
const WEB_CLOSE_KEY: Uuid = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0226);
const WEB_REOPEN_KEY: Uuid = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0227);
const HYDRA_SUBJECT: &str = "cluster-user-0221";
const READER_SUBJECT: &str = "cluster-user-0222";

#[test]
fn native_grpc_and_grpc_web_share_issue_contracts() -> Result<(), Box<dyn Error + Send + Sync>> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(issue_contract())
}

async fn issue_contract() -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(database.client()?).await?;
    let jwks = jwks_server().await;
    let token = hydra_token(&jwks.uri(), HYDRA_SUBJECT)?;
    let reader_token = hydra_token(&jwks.uri(), READER_SUBJECT)?;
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

    let mut client = IssueServiceClient::connect(format!("http://{address}")).await?;
    let created = prove_native_contract(&mut client, &token, &reader_token).await?;
    prove_grpc_web_contract(address, &token, &created).await?;

    let _shutdown_result = shutdown_tx.send(());
    server.await??;
    database.close().await
}

async fn prove_native_contract(
    client: &mut IssueServiceClient<tonic::transport::Channel>,
    token: &str,
    reader_token: &str,
) -> Result<forge_protocol::v1::Issue, Box<dyn Error + Send + Sync>> {
    let created = client
        .create_issue(create_request(token, "First issue")?)
        .await?
        .into_inner()
        .issue
        .ok_or("CreateIssue omitted its issue")?;
    assert_eq!(created.number, 1);
    assert_eq!(created.author, "alice");
    assert_eq!(created.state, IssueState::Open as i32);
    let replay = client
        .create_issue(create_request(token, "First issue")?)
        .await?
        .into_inner()
        .issue
        .ok_or("CreateIssue replay omitted its issue")?;
    assert_eq!(replay, created);

    prove_native_state_lifecycle(client, token, reader_token, &created).await?;

    prove_native_comments(client, token, reader_token, &created).await?;

    let listed = client
        .list_issues(list_request(token, 30)?)
        .await?
        .into_inner()
        .issues;
    assert_eq!(listed, [issue_summary(&created)]);
    let reader_list = client
        .list_issues(list_request(reader_token, 1)?)
        .await?
        .into_inner()
        .issues;
    assert_eq!(reader_list, [issue_summary(&created)]);

    prove_native_lookup(client, token, reader_token, &created).await?;

    let Err(invalid_limit) = client.list_issues(list_request(token, 0)?).await else {
        return Err("zero issue-list limit was accepted".into());
    };
    assert_eq!(invalid_limit.code(), Code::InvalidArgument);
    let mut invalid_state = list_request(token, 30)?;
    invalid_state.get_mut().state = 99;
    let Err(invalid_state) = client.list_issues(invalid_state).await else {
        return Err("unknown issue-list state was accepted".into());
    };
    assert_eq!(invalid_state.code(), Code::InvalidArgument);

    let Err(denied) = client
        .create_issue(create_request(reader_token, "Denied")?)
        .await
    else {
        return Err("read-only actor created an issue".into());
    };
    assert_eq!(denied.code(), Code::PermissionDenied);

    let mut invalid_request = create_request(token, "invalid\0title")?;
    "60000000-0000-0000-0000-000000000224"
        .clone_into(&mut invalid_request.get_mut().idempotency_key);
    let Err(invalid) = client.create_issue(invalid_request).await else {
        return Err("issue title containing NUL was accepted".into());
    };
    assert_eq!(invalid.code(), Code::InvalidArgument);

    for (key, title) in [
        ("60000000-0000-0000-0000-000000000225", "forged\n#999 row"),
        ("60000000-0000-0000-0000-000000000226", "\u{1b}[2J"),
    ] {
        let mut invalid_request = create_request(token, title)?;
        key.clone_into(&mut invalid_request.get_mut().idempotency_key);
        let Err(invalid) = client.create_issue(invalid_request).await else {
            return Err("issue title containing a terminal control was accepted".into());
        };
        assert_eq!(invalid.code(), Code::InvalidArgument);
    }
    Ok(created)
}

async fn prove_native_state_lifecycle(
    client: &mut IssueServiceClient<tonic::transport::Channel>,
    token: &str,
    reader_token: &str,
    created: &forge_protocol::v1::Issue,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let closed = client
        .set_issue_state(state_request(token, CLOSE_KEY, IssueState::Closed)?)
        .await?
        .into_inner();
    assert_eq!(closed.issue_number, created.number);
    assert_eq!(closed.state, IssueState::Closed as i32);
    let replay = client
        .set_issue_state(state_request(token, CLOSE_KEY, IssueState::Closed)?)
        .await?
        .into_inner();
    assert_eq!(replay, closed);
    let viewed = client
        .get_issue(get_request(token, created.number)?)
        .await?
        .into_inner()
        .issue
        .ok_or("GetIssue omitted the closed issue")?;
    assert_eq!(viewed.state, IssueState::Closed as i32);
    assert!(
        client
            .list_issues(list_state_request(token, 30, IssueStateFilter::Open)?)
            .await?
            .into_inner()
            .issues
            .is_empty()
    );
    let closed_list = client
        .list_issues(list_state_request(token, 30, IssueStateFilter::Closed)?)
        .await?
        .into_inner()
        .issues;
    assert_eq!(closed_list, [issue_summary(&viewed)]);

    let Err(conflict) = client
        .set_issue_state(state_request(token, CLOSE_KEY, IssueState::Open)?)
        .await
    else {
        return Err("conflicting issue-state idempotency reuse succeeded".into());
    };
    assert_eq!(conflict.code(), Code::FailedPrecondition);
    let Err(denied) = client
        .set_issue_state(state_request(
            reader_token,
            Uuid::new_v4(),
            IssueState::Open,
        )?)
        .await
    else {
        return Err("read-only actor reopened an issue".into());
    };
    assert_eq!(denied.code(), Code::NotFound);

    let reopened = client
        .set_issue_state(state_request(token, REOPEN_KEY, IssueState::Open)?)
        .await?
        .into_inner();
    assert_eq!(reopened.state, IssueState::Open as i32);
    let Err(invalid) = client
        .set_issue_state(state_request(
            token,
            Uuid::new_v4(),
            IssueState::Unspecified,
        )?)
        .await
    else {
        return Err("unspecified issue state was accepted".into());
    };
    assert_eq!(invalid.code(), Code::InvalidArgument);
    Ok(())
}

async fn prove_native_comments(
    client: &mut IssueServiceClient<tonic::transport::Channel>,
    token: &str,
    reader_token: &str,
    created: &forge_protocol::v1::Issue,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let comment = client
        .create_issue_comment(comment_request(
            reader_token,
            COMMENT_KEY,
            "Reader feedback",
        )?)
        .await?
        .into_inner()
        .comment
        .ok_or("CreateIssueComment omitted its comment")?;
    assert_eq!(comment.issue_id, created.issue_id);
    assert_eq!(comment.author, "reader");
    assert_eq!(comment.body, "Reader feedback");
    let replayed = client
        .create_issue_comment(comment_request(
            reader_token,
            COMMENT_KEY,
            "Reader feedback",
        )?)
        .await?
        .into_inner()
        .comment
        .ok_or("CreateIssueComment replay omitted its comment")?;
    assert_eq!(replayed, comment);
    let response = client
        .create_issue_comment(comment_request(token, SECOND_COMMENT_KEY, "Author reply")?)
        .await?
        .into_inner()
        .comment
        .ok_or("CreateIssueComment omitted the reply")?;
    let first_page = client
        .list_issue_comments(comment_list_request(token, 1, "")?)
        .await?
        .into_inner();
    assert_eq!(first_page.comments, [comment]);
    assert!(!first_page.next_page_token.is_empty());
    let second_page = client
        .list_issue_comments(comment_list_request(
            reader_token,
            1,
            &first_page.next_page_token,
        )?)
        .await?
        .into_inner();
    assert_eq!(second_page.comments, [response]);
    assert!(second_page.next_page_token.is_empty());
    prove_native_comment_failures(client, token).await
}

async fn prove_native_comment_failures(
    client: &mut IssueServiceClient<tonic::transport::Channel>,
    token: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let Err(empty) = client
        .create_issue_comment(comment_request(token, Uuid::new_v4(), "")?)
        .await
    else {
        return Err("empty issue comment was accepted".into());
    };
    assert_eq!(empty.code(), Code::InvalidArgument);
    let Err(nul) = client
        .create_issue_comment(comment_request(token, Uuid::new_v4(), "bad\0comment")?)
        .await
    else {
        return Err("NUL issue comment was accepted".into());
    };
    assert_eq!(nul.code(), Code::InvalidArgument);
    let Err(invalid_page_size) = client
        .list_issue_comments(comment_list_request(token, 101, "")?)
        .await
    else {
        return Err("oversized comment page was accepted".into());
    };
    assert_eq!(invalid_page_size.code(), Code::InvalidArgument);
    let Err(invalid_cursor) = client
        .list_issue_comments(comment_list_request(token, 1, "not-a-cursor")?)
        .await
    else {
        return Err("invalid comment cursor was accepted".into());
    };
    assert_eq!(invalid_cursor.code(), Code::InvalidArgument);
    let mut missing = comment_list_request(token, 1, "")?;
    missing.get_mut().issue_number = 99;
    let Err(missing) = client.list_issue_comments(missing).await else {
        return Err("missing issue comments were listed".into());
    };
    assert_eq!(missing.code(), Code::NotFound);
    Ok(())
}

async fn prove_native_lookup(
    client: &mut IssueServiceClient<tonic::transport::Channel>,
    token: &str,
    reader_token: &str,
    created: &forge_protocol::v1::Issue,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let viewed = client
        .get_issue(get_request(token, 1)?)
        .await?
        .into_inner()
        .issue
        .ok_or("GetIssue omitted its issue")?;
    assert_eq!(&viewed, created);
    let reader_view = client
        .get_issue(get_request(reader_token, 1)?)
        .await?
        .into_inner()
        .issue
        .ok_or("reader GetIssue omitted its issue")?;
    assert_eq!(&reader_view, created);

    let Err(missing) = client.get_issue(get_request(token, 99)?).await else {
        return Err("missing issue lookup succeeded".into());
    };
    assert_eq!(missing.code(), Code::NotFound);
    let Err(invalid_number) = client.get_issue(get_request(token, 0)?).await else {
        return Err("zero issue number was accepted".into());
    };
    assert_eq!(invalid_number.code(), Code::InvalidArgument);
    Ok(())
}

async fn prove_grpc_web_contract(
    address: SocketAddr,
    token: &str,
    created: &forge_protocol::v1::Issue,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let web: forge_protocol::v1::CreateIssueResponse = grpc_web_unary(
        address,
        "forge.v1.IssueService",
        "CreateIssue",
        token,
        CreateIssueRequest {
            idempotency_key: IDEMPOTENCY_KEY.to_string(),
            owner: "alice".to_owned(),
            repository: "project".to_owned(),
            title: "First issue".to_owned(),
            body: "Do the work".to_owned(),
        }
        .encode_to_vec(),
    )
    .await?;
    assert_eq!(web.issue.as_ref(), Some(created));

    let listed: forge_protocol::v1::ListIssuesResponse = grpc_web_unary(
        address,
        "forge.v1.IssueService",
        "ListIssues",
        token,
        ListIssuesRequest {
            owner: "alice".to_owned(),
            repository: "project".to_owned(),
            limit: 30,
            state: IssueStateFilter::Open as i32,
        }
        .encode_to_vec(),
    )
    .await?;
    assert_eq!(listed.issues, [issue_summary(created)]);

    let viewed: forge_protocol::v1::GetIssueResponse = grpc_web_unary(
        address,
        "forge.v1.IssueService",
        "GetIssue",
        token,
        GetIssueRequest {
            owner: "alice".to_owned(),
            repository: "project".to_owned(),
            number: 1,
        }
        .encode_to_vec(),
    )
    .await?;
    assert_eq!(viewed.issue.as_ref(), Some(created));

    prove_grpc_web_state_lifecycle(address, token).await?;
    prove_grpc_web_comments(address, token).await?;

    let Err(error) = grpc_web_unary::<forge_protocol::v1::CreateIssueResponse>(
        address,
        "forge.v1.IssueService",
        "CreateIssue",
        "wrong-token",
        CreateIssueRequest {
            idempotency_key: IDEMPOTENCY_KEY.to_string(),
            owner: "alice".to_owned(),
            repository: "project".to_owned(),
            title: "First issue".to_owned(),
            body: "Do the work".to_owned(),
        }
        .encode_to_vec(),
    )
    .await
    else {
        return Err("gRPC-Web accepted an invalid token".into());
    };
    assert!(error.to_string().contains("grpc-status: 16"));
    Ok(())
}

async fn prove_grpc_web_state_lifecycle(
    address: SocketAddr,
    token: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let closed: forge_protocol::v1::SetIssueStateResponse = grpc_web_unary(
        address,
        "forge.v1.IssueService",
        "SetIssueState",
        token,
        SetIssueStateRequest {
            idempotency_key: WEB_CLOSE_KEY.to_string(),
            owner: "alice".to_owned(),
            repository: "project".to_owned(),
            issue_number: 1,
            state: IssueState::Closed as i32,
        }
        .encode_to_vec(),
    )
    .await?;
    assert_eq!(closed.state, IssueState::Closed as i32);
    let closed_list: forge_protocol::v1::ListIssuesResponse = grpc_web_unary(
        address,
        "forge.v1.IssueService",
        "ListIssues",
        token,
        ListIssuesRequest {
            owner: "alice".to_owned(),
            repository: "project".to_owned(),
            limit: 30,
            state: IssueStateFilter::Closed as i32,
        }
        .encode_to_vec(),
    )
    .await?;
    assert_eq!(closed_list.issues.len(), 1);
    let reopened: forge_protocol::v1::SetIssueStateResponse = grpc_web_unary(
        address,
        "forge.v1.IssueService",
        "SetIssueState",
        token,
        SetIssueStateRequest {
            idempotency_key: WEB_REOPEN_KEY.to_string(),
            owner: "alice".to_owned(),
            repository: "project".to_owned(),
            issue_number: 1,
            state: IssueState::Open as i32,
        }
        .encode_to_vec(),
    )
    .await?;
    assert_eq!(reopened.state, IssueState::Open as i32);
    Ok(())
}

async fn prove_grpc_web_comments(
    address: SocketAddr,
    token: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let comment: forge_protocol::v1::CreateIssueCommentResponse = grpc_web_unary(
        address,
        "forge.v1.IssueService",
        "CreateIssueComment",
        token,
        CreateIssueCommentRequest {
            idempotency_key: SECOND_COMMENT_KEY.to_string(),
            owner: "alice".to_owned(),
            repository: "project".to_owned(),
            issue_number: 1,
            body: "Author reply".to_owned(),
        }
        .encode_to_vec(),
    )
    .await?;
    assert_eq!(
        comment.comment.as_ref().map(|value| value.body.as_str()),
        Some("Author reply")
    );
    let comments: forge_protocol::v1::ListIssueCommentsResponse = grpc_web_unary(
        address,
        "forge.v1.IssueService",
        "ListIssueComments",
        token,
        ListIssueCommentsRequest {
            owner: "alice".to_owned(),
            repository: "project".to_owned(),
            issue_number: 1,
            page_size: 100,
            page_token: String::new(),
        }
        .encode_to_vec(),
    )
    .await?;
    assert_eq!(comments.comments.len(), 2);
    assert!(comments.next_page_token.is_empty());
    Ok(())
}

fn get_request(
    token: &str,
    number: u64,
) -> Result<Request<GetIssueRequest>, Box<dyn Error + Send + Sync>> {
    authenticated(
        token,
        GetIssueRequest {
            owner: "alice".to_owned(),
            repository: "project".to_owned(),
            number,
        },
    )
}

fn comment_request(
    token: &str,
    key: Uuid,
    body: &str,
) -> Result<Request<CreateIssueCommentRequest>, Box<dyn Error + Send + Sync>> {
    authenticated(
        token,
        CreateIssueCommentRequest {
            idempotency_key: key.to_string(),
            owner: "alice".to_owned(),
            repository: "project".to_owned(),
            issue_number: 1,
            body: body.to_owned(),
        },
    )
}

fn comment_list_request(
    token: &str,
    page_size: u32,
    page_token: &str,
) -> Result<Request<ListIssueCommentsRequest>, Box<dyn Error + Send + Sync>> {
    authenticated(
        token,
        ListIssueCommentsRequest {
            owner: "alice".to_owned(),
            repository: "project".to_owned(),
            issue_number: 1,
            page_size,
            page_token: page_token.to_owned(),
        },
    )
}

fn list_request(
    token: &str,
    limit: u32,
) -> Result<Request<ListIssuesRequest>, Box<dyn Error + Send + Sync>> {
    authenticated(
        token,
        ListIssuesRequest {
            owner: "alice".to_owned(),
            repository: "project".to_owned(),
            limit,
            state: IssueStateFilter::Open as i32,
        },
    )
}

fn list_state_request(
    token: &str,
    limit: u32,
    state: IssueStateFilter,
) -> Result<Request<ListIssuesRequest>, Box<dyn Error + Send + Sync>> {
    authenticated(
        token,
        ListIssuesRequest {
            owner: "alice".to_owned(),
            repository: "project".to_owned(),
            limit,
            state: state as i32,
        },
    )
}

fn state_request(
    token: &str,
    key: Uuid,
    state: IssueState,
) -> Result<Request<SetIssueStateRequest>, Box<dyn Error + Send + Sync>> {
    authenticated(
        token,
        SetIssueStateRequest {
            idempotency_key: key.to_string(),
            owner: "alice".to_owned(),
            repository: "project".to_owned(),
            issue_number: 1,
            state: state as i32,
        },
    )
}

fn issue_summary(issue: &forge_protocol::v1::Issue) -> forge_protocol::v1::IssueSummary {
    forge_protocol::v1::IssueSummary {
        issue_id: issue.issue_id.clone(),
        repository_id: issue.repository_id.clone(),
        number: issue.number,
        author: issue.author.clone(),
        title: issue.title.clone(),
        created_at_unix_seconds: issue.created_at_unix_seconds,
        state: issue.state,
    }
}

fn create_request(
    token: &str,
    title: &str,
) -> Result<Request<CreateIssueRequest>, Box<dyn Error + Send + Sync>> {
    authenticated(
        token,
        CreateIssueRequest {
            idempotency_key: IDEMPOTENCY_KEY.to_string(),
            owner: "alice".to_owned(),
            repository: "project".to_owned(),
            title: title.to_owned(),
            body: "Do the work".to_owned(),
        },
    )
}

async fn seed_repository(client: &tokio_postgres::Client) -> Result<(), tokio_postgres::Error> {
    client
        .execute(
            "INSERT INTO actors (id, kind, handle) VALUES \
             ($1, 'human', 'alice'), ($2, 'human', 'reader')",
            &[&ACTOR_ID, &READER_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO hydra_identities (subject, actor_id) VALUES ($1, $2), ($3, $4)",
            &[&HYDRA_SUBJECT, &ACTOR_ID, &READER_SUBJECT, &READER_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO repositories (id, object_format, owner_actor_id, name) \
             VALUES ($1, 'sha1', $2, 'project')",
            &[&REPOSITORY_ID, &ACTOR_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO repository_permissions (repository_id, actor_id, permission) \
             VALUES ($1, $2, 'write'), ($1, $3, 'read')",
            &[&REPOSITORY_ID, &ACTOR_ID, &READER_ID],
        )
        .await?;
    Ok(())
}
