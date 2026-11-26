//! Public `forge commit show` and command-help behavior.

use std::{error::Error, process::Command, sync::Arc};

use axum::Router;
use base64 as _;
use chrono as _;
use clap as _;
use forge_cli as _;
use forge_core as _;
use forge_objects as _;
use forge_protocol::v1::{
    CommitSummary, CompareCommitsRequest, CompareCommitsResponse, GetBlobRequest, GetBlobResponse,
    GetCommitRequest, GetCommitResponse, GetTreeRequest, GetTreeResponse, GitSignature,
    ListCommitsRequest, ListCommitsResponse,
    source_service_server::{SourceService, SourceServiceServer},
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
use tokio::{net::TcpListener, sync::oneshot};
use toml_edit as _;
use tonic::{Request, Response, Status};
use ureq as _;
use url as _;
use uuid as _;
use webbrowser as _;

const REPOSITORY_ID: &str = "70000000-0000-0000-0000-000000000152";
const COMMIT_ID: &str = "1111111111111111111111111111111111111111";
const MALFORMED_COMMIT_ID: &str = "4444444444444444444444444444444444444444";
const TREE_ID: &str = "2222222222222222222222222222222222222222";
const PARENT_ID: &str = "3333333333333333333333333333333333333333";

#[derive(Clone, Default)]
struct RecordingSourceService {
    request: Arc<tokio::sync::Mutex<Option<RecordedRequest>>>,
    list_request: Arc<tokio::sync::Mutex<Option<ListCommitsRequest>>>,
}

#[derive(Clone)]
struct RecordedRequest {
    authorization: String,
    repository_id: String,
    ref_name: String,
    commit_id: String,
}

#[tonic::async_trait]
impl SourceService for RecordingSourceService {
    type GetBlobStream = tonic::codegen::BoxStream<GetBlobResponse>;

    async fn get_commit(
        &self,
        request: Request<GetCommitRequest>,
    ) -> Result<Response<GetCommitResponse>, Status> {
        let authorization = request
            .metadata()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| Status::unauthenticated("missing authorization"))?
            .to_owned();
        let query = request.into_inner();
        let malformed = query.commit_id == MALFORMED_COMMIT_ID;
        *self.request.lock().await = Some(RecordedRequest {
            authorization,
            repository_id: query.repository_id,
            ref_name: query.ref_name.clone(),
            commit_id: query.commit_id,
        });
        Ok(Response::new(GetCommitResponse {
            commit_id: COMMIT_ID.to_owned(),
            ref_name: query.ref_name,
            generation: 7,
            tree_id: TREE_ID.to_owned(),
            parent_ids: vec![PARENT_ID.to_owned()],
            author: Some(GitSignature {
                name: b"Al\xffce".to_vec(),
                email: b"alice@example.com".to_vec(),
                timestamp_seconds: 1_700_000_000,
                timezone_offset_seconds: 5_400,
            }),
            committer: Some(GitSignature {
                name: b"Bob".to_vec(),
                email: b"bob@example.com".to_vec(),
                timestamp_seconds: 1_700_000_300,
                timezone_offset_seconds: if malformed { 1 } else { -9_000 },
            }),
            encoding: Some(b"ISO-8859-1".to_vec()),
            message: b"subject\xff\n".to_vec(),
        }))
    }

    async fn list_commits(
        &self,
        request: Request<ListCommitsRequest>,
    ) -> Result<Response<ListCommitsResponse>, Status> {
        let query = request.into_inner();
        *self.list_request.lock().await = Some(query.clone());
        Ok(Response::new(ListCommitsResponse {
            ref_name: query.ref_name,
            head_commit_id: COMMIT_ID.to_owned(),
            generation: 7,
            commits: vec![CommitSummary {
                commit_id: COMMIT_ID.to_owned(),
                parent_ids: vec![PARENT_ID.to_owned()],
                author: Some(GitSignature {
                    name: "Ali\u{202e}ce".as_bytes().to_vec(),
                    email: b"alice@example.com".to_vec(),
                    timestamp_seconds: 1_700_000_000,
                    timezone_offset_seconds: 0,
                }),
                committer: Some(GitSignature {
                    name: b"Alice".to_vec(),
                    email: b"alice@example.com".to_vec(),
                    timestamp_seconds: 1_700_000_000,
                    timezone_offset_seconds: 0,
                }),
                message: b"Initial commit\n\nBody\n".to_vec(),
            }],
            next_page_token: "next".to_owned(),
        }))
    }

    async fn get_tree(
        &self,
        _request: Request<GetTreeRequest>,
    ) -> Result<Response<GetTreeResponse>, Status> {
        Err(Status::unimplemented(
            "tree reads are not used by this fixture",
        ))
    }

    async fn get_blob(
        &self,
        _request: Request<GetBlobRequest>,
    ) -> Result<Response<Self::GetBlobStream>, Status> {
        Err(Status::unimplemented(
            "blob reads are not used by this fixture",
        ))
    }

    async fn compare_commits(
        &self,
        _request: Request<CompareCommitsRequest>,
    ) -> Result<Response<CompareCommitsResponse>, Status> {
        Err(Status::unimplemented(
            "commit comparisons are not used by this fixture",
        ))
    }
}

#[test]
fn malformed_commit_metadata_leaves_stdout_empty() -> Result<(), Box<dyn Error + Send + Sync>> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(malformed_commit_contract())
}

async fn malformed_commit_contract() -> Result<(), Box<dyn Error + Send + Sync>> {
    let app = Router::new().merge(
        tonic::service::Routes::new(SourceServiceServer::new(RecordingSourceService::default()))
            .into_axum_router(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                drop(shutdown_rx.await);
            })
            .await
    });

    let output = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_forge"))
            .env("FORGE_TOKEN", "cli-test-token")
            .args([
                "commit",
                "show",
                "--server",
                &format!("http://{address}"),
                "--repository",
                REPOSITORY_ID,
                "--ref",
                "refs/heads/main",
                MALFORMED_COMMIT_ID,
            ])
            .output()
    })
    .await??;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());

    let _shutdown_result = shutdown_tx.send(());
    server.await??;
    Ok(())
}

#[test]
fn commit_show_prints_byte_preserving_ref_pinned_metadata()
-> Result<(), Box<dyn Error + Send + Sync>> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(commit_show_contract())
}

async fn commit_show_contract() -> Result<(), Box<dyn Error + Send + Sync>> {
    let service = RecordingSourceService::default();
    let recorded = Arc::clone(&service.request);
    let app = Router::new()
        .merge(tonic::service::Routes::new(SourceServiceServer::new(service)).into_axum_router());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                drop(shutdown_rx.await);
            })
            .await
    });

    let output = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_forge"))
            .env("FORGE_TOKEN", "cli-test-token")
            .args([
                "commit",
                "show",
                "--server",
                &format!("http://{address}"),
                "--repository",
                REPOSITORY_ID,
                "--ref",
                "refs/heads/main",
                COMMIT_ID,
            ])
            .output()
    })
    .await??;
    assert!(
        output.status.success(),
        "forge commit show failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut expected = format!(
        "commit {COMMIT_ID}\nref refs/heads/main\ngeneration 7\ntree {TREE_ID}\nparent {PARENT_ID}\n"
    )
    .into_bytes();
    expected.extend_from_slice(b"author Al\xffce <alice@example.com> 1700000000 +0130\n");
    expected.extend_from_slice(b"committer Bob <bob@example.com> 1700000300 -0230\n");
    expected.extend_from_slice(b"encoding ISO-8859-1\n\nsubject\xff\n");
    assert_eq!(output.stdout, expected);
    assert!(!String::from_utf8(output.stderr)?.contains("cli-test-token"));

    let request = recorded
        .lock()
        .await
        .clone()
        .ok_or("CLI did not call source service")?;
    assert_eq!(request.authorization, "Bearer cli-test-token");
    assert_eq!(request.repository_id, REPOSITORY_ID);
    assert_eq!(request.ref_name, "refs/heads/main");
    assert_eq!(request.commit_id, COMMIT_ID);

    let _shutdown_result = shutdown_tx.send(());
    server.await??;
    Ok(())
}

#[test]
fn bare_command_and_help_print_the_organized_menu() -> Result<(), Box<dyn Error>> {
    let bare = Command::new(env!("CARGO_BIN_EXE_forge")).output()?;
    let explicit = Command::new(env!("CARGO_BIN_EXE_forge"))
        .arg("--help")
        .output()?;
    let help_command = Command::new(env!("CARGO_BIN_EXE_forge"))
        .arg("help")
        .output()?;

    assert!(bare.status.success());
    assert!(bare.stderr.is_empty());
    assert!(explicit.status.success());
    assert!(explicit.stderr.is_empty());
    assert!(help_command.status.success());
    assert!(help_command.stderr.is_empty());
    assert_eq!(bare.stdout, explicit.stdout);
    assert_eq!(bare.stdout, help_command.stdout);
    assert_eq!(
        String::from_utf8(bare.stdout)?,
        r"Forge
Git hosting and collaboration for humans and AI agents.

Usage: forge <COMMAND>

Getting started:
  auth         Authenticate with Forge
  health       Check whether a Forge server is reachable and healthy
  repo         Manage Forge repositories

Collaboration:
  issue        Work with repository issues
  change       Work with repository changes

Repository inspection:
  branch       Inspect published branches
  commit       Inspect published commits

Operations:
  audit        Inspect repository mutation history
  publication  Inspect accepted publications

Options:
  -h, --help     Print help
  -V, --version  Print version

Examples:
  forge auth login
  forge repo create <name>
  forge issue list
  forge change list

Run 'forge <command> --help' for details.
"
    );
    Ok(())
}

#[test]
fn commit_help_exposes_history_listing() -> Result<(), Box<dyn Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_forge"))
        .args(["commit", "--help"])
        .output()?;

    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout)?.contains("list"));
    assert!(output.stderr.is_empty());
    Ok(())
}

#[test]
fn commit_list_defaults_to_markdown_and_supports_json() -> Result<(), Box<dyn Error + Send + Sync>>
{
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(commit_list_contract())
}

async fn commit_list_contract() -> Result<(), Box<dyn Error + Send + Sync>> {
    let service = RecordingSourceService::default();
    let recorded = Arc::clone(&service.list_request);
    let app = Router::new()
        .merge(tonic::service::Routes::new(SourceServiceServer::new(service)).into_axum_router());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move { drop(shutdown_rx.await) })
            .await
    });
    let server_origin = format!("http://{address}");
    let repository = tempfile::tempdir()?;
    assert!(
        Command::new("git")
            .args(["init", "--initial-branch=main"])
            .arg(repository.path())
            .status()?
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(repository.path())
            .args([
                "remote",
                "add",
                "origin",
                &format!("{server_origin}/alice/project.git")
            ])
            .status()?
            .success()
    );
    for (json, expected) in [
        (
            false,
            "# main\n\n- `1111111` Initial commit — Ali\\u{202e}ce — 2023-11-14T22:13:20Z\n",
        ),
        (true, "\"message_base64\":\"SW5pdGlhbCBjb21taXQKCkJvZHkK\""),
    ] {
        let mut arguments = vec!["commit", "list", "--server", &server_origin];
        if json {
            arguments.push("--json");
        }
        let output = Command::new(env!("CARGO_BIN_EXE_forge"))
            .current_dir(repository.path())
            .env("FORGE_TOKEN", "cli-test-token")
            .args(arguments)
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout)?;
        if json {
            assert!(stdout.contains(expected));
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&stdout)?["generation"],
                7
            );
        } else {
            assert_eq!(stdout, expected);
        }
    }
    prove_detached_default(repository.path(), &server_origin)?;
    let request = recorded
        .lock()
        .await
        .clone()
        .ok_or("missing list request")?;
    assert_eq!(request.owner, "alice");
    assert_eq!(request.repository, "project");
    assert!(request.ref_name.is_empty());
    let _shutdown_result = shutdown_tx.send(());
    server.await??;
    Ok(())
}

fn prove_detached_default(
    repository: &std::path::Path,
    server_origin: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    assert!(
        Command::new("git")
            .current_dir(repository)
            .args([
                "-c",
                "user.name=Forge Test",
                "-c",
                "user.email=forge@example.test",
                "commit",
                "--allow-empty",
                "-m",
                "detached fixture",
            ])
            .status()?
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(repository)
            .args(["checkout", "--detach"])
            .status()?
            .success()
    );
    let output = Command::new(env!("CARGO_BIN_EXE_forge"))
        .current_dir(repository)
        .env("FORGE_TOKEN", "cli-test-token")
        .args(["commit", "list", "--server", server_origin])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}
