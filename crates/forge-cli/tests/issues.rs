//! Public issue-command CLI behavior.

use std::{error::Error, ffi::OsString, process::Command, sync::Arc};

use axum::Router;
use base64 as _;
use chrono as _;
use clap as _;
use forge_core as _;
use forge_objects as _;
use forge_protocol::v1::{
    CreateIssueCommentRequest, CreateIssueCommentResponse, CreateIssueRequest, CreateIssueResponse,
    GetIssueRequest, GetIssueResponse, Issue, IssueComment, IssueState, IssueSummary,
    ListIssueCommentsRequest, ListIssueCommentsResponse, ListIssuesRequest, ListIssuesResponse,
    SetIssueStateRequest, SetIssueStateResponse,
    issue_service_server::{IssueService, IssueServiceServer},
};
use getrandom as _;
use home as _;
use http_body_util as _;
use hyper as _;
use hyper_util as _;
use rustls as _;
use serde as _;
use serde_json as _;
use sha2 as _;
use tempfile as _;
use thiserror as _;
use toml_edit as _;
use tonic::{Request, Response, Status};
use ureq as _;
use url as _;
use uuid as _;
use webbrowser as _;

#[test]
fn issue_help_exposes_lifecycle_and_discussion_commands() -> Result<(), Box<dyn Error>> {
    let runtime = tokio::runtime::Builder::new_current_thread().build()?;
    let mut output = Vec::new();
    runtime.block_on(forge_cli::run(
        [
            OsString::from("forge"),
            OsString::from("issue"),
            OsString::from("--help"),
        ],
        &mut output,
    ))?;
    let output = String::from_utf8(output)?;
    assert!(output.contains("create"));
    assert!(output.contains("list"));
    assert!(output.contains("view"));
    assert!(output.contains("comment"));
    assert!(output.contains("close"));
    assert!(output.contains("reopen"));
    Ok(())
}

#[derive(Clone, Default)]
struct RecordingIssueService {
    requests: Arc<tokio::sync::Mutex<Vec<String>>>,
}

#[tonic::async_trait]
impl IssueService for RecordingIssueService {
    async fn set_issue_state(
        &self,
        request: Request<SetIssueStateRequest>,
    ) -> Result<Response<SetIssueStateResponse>, Status> {
        require_auth(&request)?;
        let request = request.into_inner();
        self.requests.lock().await.push(format!(
            "state:{}/{}:{}:{}",
            request.owner, request.repository, request.issue_number, request.state
        ));
        Ok(Response::new(SetIssueStateResponse {
            issue_number: request.issue_number,
            state: request.state,
        }))
    }

    async fn create_issue_comment(
        &self,
        request: Request<CreateIssueCommentRequest>,
    ) -> Result<Response<CreateIssueCommentResponse>, Status> {
        require_auth(&request)?;
        let request = request.into_inner();
        self.requests.lock().await.push(format!(
            "comment:{}/{}:{}:{}",
            request.owner, request.repository, request.issue_number, request.body
        ));
        Ok(Response::new(CreateIssueCommentResponse {
            comment: Some(issue_comment(&request.body)),
        }))
    }

    async fn list_issue_comments(
        &self,
        request: Request<ListIssueCommentsRequest>,
    ) -> Result<Response<ListIssueCommentsResponse>, Status> {
        require_auth(&request)?;
        let request = request.into_inner();
        self.requests.lock().await.push(format!(
            "comments:{}/{}:{}:{}:{}",
            request.owner,
            request.repository,
            request.issue_number,
            request.page_size,
            request.page_token
        ));
        Ok(Response::new(ListIssueCommentsResponse {
            comments: vec![issue_comment("Looks good\u{1b}[2J")],
            next_page_token: String::new(),
        }))
    }

    async fn create_issue(
        &self,
        request: Request<CreateIssueRequest>,
    ) -> Result<Response<CreateIssueResponse>, Status> {
        require_auth(&request)?;
        let request = request.into_inner();
        self.requests
            .lock()
            .await
            .push(format!("create:{}/{}", request.owner, request.repository));
        Ok(Response::new(CreateIssueResponse {
            issue: Some(issue(1, &request.title, &request.body)),
        }))
    }

    async fn list_issues(
        &self,
        request: Request<ListIssuesRequest>,
    ) -> Result<Response<ListIssuesResponse>, Status> {
        require_auth(&request)?;
        let request = request.into_inner();
        self.requests.lock().await.push(format!(
            "list:{}/{}:{}:{}",
            request.owner, request.repository, request.limit, request.state
        ));
        Ok(Response::new(ListIssuesResponse {
            issues: vec![
                issue_summary(2, "Second", IssueState::Closed),
                issue_summary(1, "First", IssueState::Open),
            ],
        }))
    }

    async fn get_issue(
        &self,
        request: Request<GetIssueRequest>,
    ) -> Result<Response<GetIssueResponse>, Status> {
        require_auth(&request)?;
        let request = request.into_inner();
        self.requests.lock().await.push(format!(
            "view:{}/{}:{}",
            request.owner, request.repository, request.number
        ));
        Ok(Response::new(GetIssueResponse {
            issue: Some(issue(request.number, "First", "Body\u{1b}[2J")),
        }))
    }
}

#[test]
fn issue_commands_infer_the_current_forge_repository() -> Result<(), Box<dyn Error + Send + Sync>> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(issue_command_contract())
}

async fn issue_command_contract() -> Result<(), Box<dyn Error + Send + Sync>> {
    let service = RecordingIssueService::default();
    let requests = Arc::clone(&service.requests);
    let app = Router::new()
        .merge(tonic::service::Routes::new(IssueServiceServer::new(service)).into_axum_router());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                drop(shutdown_rx.await);
            })
            .await
    });

    let workspace = tempfile::tempdir()?;
    let repository = workspace.path().join("repository");
    git(&["init", "--initial-branch=main", path(&repository)?])?;
    git(&[
        "-C",
        path(&repository)?,
        "remote",
        "add",
        "forge",
        &format!("http://{address}/alice/project.git"),
    ])?;

    let server_origin = format!("http://{address}");
    prove_create_and_lifecycle_commands(&repository, &server_origin).await?;
    prove_comment_command(&repository, &server_origin).await?;
    prove_view_commands(&repository, &server_origin).await?;

    assert_eq!(
        *requests.lock().await,
        [
            "create:alice/project",
            "list:alice/project:30:1",
            "list:alice/project:30:2",
            "state:alice/project:1:2",
            "state:alice/project:1:1",
            "comment:alice/project:1:Ship it",
            "view:alice/project:1",
            "comments:alice/project:1:100:",
            "view:alice/project:1",
            "comments:alice/project:1:100:"
        ]
    );

    let _shutdown_result = shutdown_tx.send(());
    server.await??;
    Ok(())
}

async fn prove_create_and_lifecycle_commands(
    repository: &std::path::Path,
    server_origin: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let create = run_forge(
        repository,
        [
            "issue",
            "create",
            "--server",
            server_origin,
            "--title",
            "First",
            "--body",
            "Body",
        ],
    )
    .await?;
    assert_success(&create, "issue create")?;
    assert_eq!(String::from_utf8(create.stdout)?, "alice/project#1 First\n");

    let list = run_forge(repository, ["issue", "list", "--server", server_origin]).await?;
    assert_success(&list, "issue list")?;
    assert_eq!(
        String::from_utf8(list.stdout)?,
        "#2 [closed] Second\n#1 [open] First\n"
    );

    let closed_list = run_forge(
        repository,
        [
            "issue",
            "list",
            "--state",
            "closed",
            "--server",
            server_origin,
        ],
    )
    .await?;
    assert_success(&closed_list, "issue list --state closed")?;

    for (command, expected) in [
        ("close", "alice/project#1 closed\n"),
        ("reopen", "alice/project#1 reopened\n"),
    ] {
        let state = run_forge(
            repository,
            ["issue", command, "1", "--server", server_origin],
        )
        .await?;
        assert_success(&state, &format!("issue {command}"))?;
        assert_eq!(String::from_utf8(state.stdout)?, expected);
    }

    Ok(())
}

async fn prove_comment_command(
    repository: &std::path::Path,
    server_origin: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let comment = run_forge(
        repository,
        [
            "issue",
            "comment",
            "1",
            "--body",
            "Ship it",
            "--server",
            server_origin,
        ],
    )
    .await?;
    assert_success(&comment, "issue comment")?;
    assert_eq!(
        String::from_utf8(comment.stdout)?,
        "alice/project#1 comment by bob\n"
    );
    Ok(())
}

async fn prove_view_commands(
    repository: &std::path::Path,
    server_origin: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let view = run_forge(
        repository,
        ["issue", "view", "1", "--server", server_origin],
    )
    .await?;
    assert_success(&view, "issue view")?;
    assert_eq!(
        String::from_utf8(view.stdout)?,
        "# First\n\n- Issue: #1\n- State: open\n- Author: alice\n- Created: 2026-04-24T03:06:40Z\n\nBody\\u{1b}[2J\n\n## Comments\n\n### bob · 2026-04-24T03:06:41Z\n\nLooks good\\u{1b}[2J\n"
    );

    let json = run_forge(
        repository,
        ["issue", "view", "1", "--json", "--server", server_origin],
    )
    .await?;
    assert_success(&json, "issue view --json")?;
    let json: serde_json::Value = serde_json::from_slice(&json.stdout)?;
    assert_eq!(
        json,
        serde_json::json!({
            "issue_id": "70000000-0000-0000-0000-000000000001",
            "repository_id": "10000000-0000-0000-0000-000000000211",
            "number": 1,
            "author": "alice",
            "title": "First",
            "body": "Body\u{1b}[2J",
            "state": "open",
            "created_at_unix_seconds": 1_777_000_000_i64,
            "comments": [{
                "comment_id": "80000000-0000-0000-0000-000000000001",
                "issue_id": "70000000-0000-0000-0000-000000000001",
                "author": "bob",
                "body": "Looks good\u{1b}[2J",
                "created_at_unix_seconds": 1_777_000_001_i64,
            }],
            "next_page_token": "",
        })
    );
    Ok(())
}

fn issue_comment(body: &str) -> IssueComment {
    IssueComment {
        comment_id: "80000000-0000-0000-0000-000000000001".to_owned(),
        issue_id: "70000000-0000-0000-0000-000000000001".to_owned(),
        author: "bob".to_owned(),
        body: body.to_owned(),
        created_at_unix_seconds: 1_777_000_001,
    }
}

fn issue(number: u64, title: &str, body: &str) -> Issue {
    Issue {
        issue_id: format!("70000000-0000-0000-0000-{number:012}"),
        repository_id: "10000000-0000-0000-0000-000000000211".to_owned(),
        number,
        author: "alice".to_owned(),
        title: title.to_owned(),
        body: body.to_owned(),
        created_at_unix_seconds: 1_777_000_000,
        state: IssueState::Open as i32,
    }
}

fn issue_summary(number: u64, title: &str, state: IssueState) -> IssueSummary {
    IssueSummary {
        issue_id: format!("70000000-0000-0000-0000-{number:012}"),
        repository_id: "10000000-0000-0000-0000-000000000211".to_owned(),
        number,
        author: "alice".to_owned(),
        title: title.to_owned(),
        created_at_unix_seconds: 1_777_000_000,
        state: state as i32,
    }
}

fn require_auth<T>(request: &Request<T>) -> Result<(), Status> {
    match request
        .metadata()
        .get("authorization")
        .and_then(|value| value.to_str().ok())
    {
        Some("Bearer cli-test-token") => Ok(()),
        _ => Err(Status::unauthenticated("missing authorization")),
    }
}

async fn run_forge<const N: usize>(
    repository: &std::path::Path,
    arguments: [&str; N],
) -> Result<std::process::Output, Box<dyn Error + Send + Sync>> {
    let repository = repository.to_owned();
    let arguments = arguments.map(str::to_owned);
    Ok(tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_forge"))
            .current_dir(repository)
            .env("FORGE_TOKEN", "cli-test-token")
            .args(arguments)
            .output()
    })
    .await??)
}

fn assert_success(
    output: &std::process::Output,
    command: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if !output.status.success() {
        return Err(format!(
            "{command} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    assert!(!String::from_utf8_lossy(&output.stderr).contains("cli-test-token"));
    Ok(())
}

fn git(arguments: &[&str]) -> Result<(), Box<dyn Error + Send + Sync>> {
    let output = Command::new("git").args(arguments).output()?;
    if !output.status.success() {
        return Err(format!("git failed: {}", String::from_utf8_lossy(&output.stderr)).into());
    }
    Ok(())
}

fn path(path: &std::path::Path) -> Result<&str, Box<dyn Error + Send + Sync>> {
    path.to_str().ok_or_else(|| "test path is not UTF-8".into())
}
