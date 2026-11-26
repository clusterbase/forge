//! Public `forge repo create` behavior against a real gRPC transport.
#[path = "repository/branch.rs"]
mod branch;
#[path = "repository/create_recovery.rs"]
mod create_recovery;
#[path = "repository/event_watch.rs"]
mod event_watch;
use axum::Router;
use base64 as _;
use chrono as _;
use clap as _;
use forge_cli as _;
use forge_core as _;
use forge_objects as _;
use forge_protocol::v1::{
    Branch, CheckRepositoryRequest, CheckRepositoryResponse, CreateRepositoryRequest,
    CreateRepositoryResponse, GetPublicationReceiptRequest, GetPublicationReceiptResponse,
    GetRepositoryEventCheckpointRequest, GetRepositoryEventCheckpointResponse,
    GetRepositoryRequest, GetRepositoryResponse, IssueGitCredentialRequest,
    IssueGitCredentialResponse, ListBranchesRequest, ListBranchesResponse, ListRepositoriesRequest,
    ListRepositoriesResponse, ListRepositoryAuditEventsRequest, ListRepositoryAuditEventsResponse,
    ProtectedRefPolicy, RepositoryAuditEvent, SetProtectedRefRequest, SetProtectedRefResponse,
    WatchRepositoryEventsRequest,
    repository_service_server::{RepositoryService, RepositoryServiceServer},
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
use std::{
    error::Error,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tempfile as _;
use thiserror as _;
use tokio::{net::TcpListener, sync::oneshot};
use toml_edit as _;
use tonic::{Request, Response, Status};
use ureq as _;
use url::Url;
use uuid as _;
use webbrowser as _;
const REPOSITORY_ID: &str = "70000000-0000-0000-0000-000000000151";
const IDEMPOTENCY_KEY: &str = "80000000-0000-0000-0000-000000000151";
type RecordedBranchRequests = Arc<tokio::sync::Mutex<Vec<(String, ListBranchesRequest)>>>;
type RecordedProtectionRequests = Arc<tokio::sync::Mutex<Vec<(String, SetProtectedRefRequest)>>>;
type RecordedAuditRequests =
    Arc<tokio::sync::Mutex<Vec<(String, ListRepositoryAuditEventsRequest)>>>;
type RecordedWatchRequests = Arc<tokio::sync::Mutex<Vec<(String, WatchRepositoryEventsRequest)>>>;
#[derive(Clone, Default)]
struct RecordingRepositoryService {
    request: Arc<tokio::sync::Mutex<Option<RecordedRequest>>>,
    branch_requests: RecordedBranchRequests,
    protection_requests: RecordedProtectionRequests,
    audit_requests: RecordedAuditRequests,
    watch_requests: RecordedWatchRequests,
    receipt_request: Arc<tokio::sync::Mutex<Option<RecordedReceiptRequest>>>,
    check_request: Arc<tokio::sync::Mutex<Option<RecordedCheckRequest>>>,
    unavailable: Arc<AtomicBool>,
}
#[derive(Clone)]
struct RecordedRequest {
    authorization: String,
    default_ref_name: String,
    idempotency_key: String,
    name: String,
}
#[derive(Clone)]
struct RecordedReceiptRequest {
    authorization: String,
    repository_id: String,
    receipt_id: String,
}
#[derive(Clone)]
struct RecordedCheckRequest {
    authorization: String,
    repository_id: String,
    repair_cache: bool,
}
#[tonic::async_trait]
impl RepositoryService for RecordingRepositoryService {
    type WatchRepositoryEventsStream =
        tonic::codegen::BoxStream<forge_protocol::v1::WatchRepositoryEventsResponse>;
    async fn list_repositories(
        &self,
        _request: Request<ListRepositoriesRequest>,
    ) -> Result<Response<ListRepositoriesResponse>, Status> {
        Err(Status::unimplemented("unused in this test"))
    }
    async fn get_repository(
        &self,
        _request: Request<GetRepositoryRequest>,
    ) -> Result<Response<GetRepositoryResponse>, Status> {
        Err(Status::unimplemented("unused in this test"))
    }
    async fn list_branches(
        &self,
        request: Request<ListBranchesRequest>,
    ) -> Result<Response<ListBranchesResponse>, Status> {
        let authorization = request
            .metadata()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| Status::unauthenticated("missing authorization"))?
            .to_owned();
        let query = request.into_inner();
        self.branch_requests
            .lock()
            .await
            .push((authorization, query));
        Ok(Response::new(ListBranchesResponse {
            branches: vec![
                Branch {
                    ref_name: "refs/heads/alpha".to_owned(),
                    head_commit_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
                    generation: 5,
                    is_default: false,
                    required_approvals: Some(2),
                },
                Branch {
                    ref_name: "refs/heads/main".to_owned(),
                    head_commit_id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
                    generation: 7,
                    is_default: true,
                    required_approvals: None,
                },
            ],
            next_page_token: "next-page".to_owned(),
        }))
    }
    async fn list_repository_audit_events(
        &self,
        request: Request<ListRepositoryAuditEventsRequest>,
    ) -> Result<Response<ListRepositoryAuditEventsResponse>, Status> {
        let authorization = request
            .metadata()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| Status::unauthenticated("missing authorization"))?
            .to_owned();
        self.audit_requests
            .lock()
            .await
            .push((authorization, request.into_inner()));
        Ok(Response::new(ListRepositoryAuditEventsResponse {
            events: vec![RepositoryAuditEvent {
                sequence: 2,
                repository_id: REPOSITORY_ID.to_owned(),
                actor_id: "40000000-0000-0000-0000-000000000151".to_owned(),
                actor: "alice".to_owned(),
                operation: "issue.create".to_owned(),
                outcome: "rejected".to_owned(),
                target: "#1".to_owned(),
                reason: Some("permission_denied".to_owned()),
                idempotency_key: Some(IDEMPOTENCY_KEY.to_owned()),
                created_at_unix_seconds: 1_700_000_000,
            }],
            next_page_token: "AAAAAAAAAAE".to_owned(),
        }))
    }
    async fn get_repository_event_checkpoint(
        &self,
        _request: Request<GetRepositoryEventCheckpointRequest>,
    ) -> Result<Response<GetRepositoryEventCheckpointResponse>, Status> {
        Err(Status::unimplemented("unused in this test"))
    }
    async fn watch_repository_events(
        &self,
        request: Request<WatchRepositoryEventsRequest>,
    ) -> Result<Response<Self::WatchRepositoryEventsStream>, Status> {
        let authorization = request
            .metadata()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| Status::unauthenticated("missing authorization"))?
            .to_owned();
        let cursor = request.get_ref().cursor.clone();
        self.watch_requests
            .lock()
            .await
            .push((authorization, request.into_inner()));
        Ok(Response::new(event_watch::responses(&cursor)))
    }
    async fn set_protected_ref(
        &self,
        request: Request<SetProtectedRefRequest>,
    ) -> Result<Response<SetProtectedRefResponse>, Status> {
        let authorization = request
            .metadata()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| Status::unauthenticated("missing authorization"))?
            .to_owned();
        let command = request.into_inner();
        let policy = command
            .required_approvals
            .map(|required_approvals| ProtectedRefPolicy {
                ref_name: command.ref_name.clone(),
                required_approvals,
            });
        self.protection_requests
            .lock()
            .await
            .push((authorization, command));
        Ok(Response::new(SetProtectedRefResponse { policy }))
    }

    async fn issue_git_credential(
        &self,
        _request: Request<IssueGitCredentialRequest>,
    ) -> Result<Response<IssueGitCredentialResponse>, Status> {
        Err(Status::unimplemented("unused in this test"))
    }

    async fn create_repository(
        &self,
        request: Request<CreateRepositoryRequest>,
    ) -> Result<Response<CreateRepositoryResponse>, Status> {
        let Some(authorization) = request
            .metadata()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
        else {
            return Err(Status::unauthenticated("missing authorization"));
        };
        let authorization = authorization.to_owned();
        let command = request.into_inner();
        *self.request.lock().await = Some(RecordedRequest {
            authorization,
            default_ref_name: command.default_ref_name.clone(),
            idempotency_key: command.idempotency_key,
            name: command.name.clone(),
        });
        if self.unavailable.load(Ordering::Relaxed) {
            return Err(Status::unavailable("outcome unknown"));
        }
        Ok(Response::new(CreateRepositoryResponse {
            repository_id: REPOSITORY_ID.to_owned(),
            default_ref_name: command.default_ref_name,
            owner: "alice".to_owned(),
            name: command.name,
        }))
    }

    async fn get_publication_receipt(
        &self,
        request: Request<GetPublicationReceiptRequest>,
    ) -> Result<Response<GetPublicationReceiptResponse>, Status> {
        let authorization = request
            .metadata()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| Status::unauthenticated("missing authorization"))?
            .to_owned();
        let query = request.into_inner();
        *self.receipt_request.lock().await = Some(RecordedReceiptRequest {
            authorization,
            repository_id: query.repository_id,
            receipt_id: query.receipt_id,
        });
        Ok(Response::new(GetPublicationReceiptResponse {
            repository_id: REPOSITORY_ID.to_owned(),
            receipt_id: IDEMPOTENCY_KEY.to_owned(),
            generation: 7,
            actor_id: "40000000-0000-0000-0000-000000000151".to_owned(),
            published_at_unix_seconds: 1_776_000_000,
            refs: vec![forge_protocol::v1::PublicationRefResult {
                ref_name: "refs/heads/main".to_owned(),
                previous_object_id: None,
                new_object_id: Some("1515151515151515151515151515151515151515".to_owned()),
            }],
        }))
    }

    async fn check_repository(
        &self,
        request: Request<CheckRepositoryRequest>,
    ) -> Result<Response<CheckRepositoryResponse>, Status> {
        let authorization = request
            .metadata()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| Status::unauthenticated("missing authorization"))?
            .to_owned();
        let query = request.into_inner();
        *self.check_request.lock().await = Some(RecordedCheckRequest {
            authorization,
            repository_id: query.repository_id,
            repair_cache: query.repair_cache,
        });
        Ok(Response::new(CheckRepositoryResponse {
            repository_id: REPOSITORY_ID.to_owned(),
            ref_count: 2,
            object_count: 7,
            object_bytes: 321,
            cache_refresh_attempted: query.repair_cache,
        }))
    }
}

#[test]
fn repo_create_prints_a_git_remote_without_persisting_the_token()
-> Result<(), Box<dyn Error + Send + Sync>> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(repo_create_contract())
}

async fn repo_create_contract() -> Result<(), Box<dyn Error + Send + Sync>> {
    let service = RecordingRepositoryService::default();
    let recorded = Arc::clone(&service.request);
    let recorded_branches = Arc::clone(&service.branch_requests);
    let recorded_protection = Arc::clone(&service.protection_requests);
    let recorded_audit = Arc::clone(&service.audit_requests);
    let recorded_watch = Arc::clone(&service.watch_requests);
    let recorded_receipt = Arc::clone(&service.receipt_request);
    let recorded_check = Arc::clone(&service.check_request);
    let unavailable = Arc::clone(&service.unavailable);
    let app = Router::new().merge(
        tonic::service::Routes::new(RepositoryServiceServer::new(service)).into_axum_router(),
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

    repository_create_from_source(address)?;
    let request = recorded
        .lock()
        .await
        .clone()
        .ok_or("CLI did not call repository service")?;
    assert_eq!(request.authorization, "Bearer cli-test-token");
    assert_eq!(request.default_ref_name, "refs/heads/master");
    uuid::Uuid::parse_str(&request.idempotency_key)?;
    assert_eq!(request.name, "source-project");
    create_recovery::preserves_github_origin(address)?;
    create_recovery::rejects_invalid_or_occupied_remote(&recorded, address).await?;
    create_recovery::prove(&recorded, address).await?;
    create_recovery::rejects_unproven_origins(&recorded, address).await?;
    source_preflight_rejections(&recorded, address).await?;

    publication_show(&recorded_receipt, address).await?;

    repository_check(&recorded_check, address, false).await?;
    repository_check(&recorded_check, address, true).await?;

    branch::list(&recorded_branches, address).await?;
    branch::protection(&recorded_protection, address).await?;
    event_watch::list(&recorded_audit, address).await?;
    event_watch::prove(&recorded_watch, address).await?;

    service_unavailable(&recorded, &unavailable, address).await?;

    let _shutdown_result = shutdown_tx.send(());
    server.await??;
    Ok(())
}

fn repository_create_from_source(
    address: std::net::SocketAddr,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let workspace = tempfile::tempdir()?;
    let source = workspace.path().join("source");
    let target = workspace.path().join("target.git");
    let state = workspace.path().join("state");
    std::fs::create_dir(&state)?;
    initialize_source(&source, "master")?;
    git(&["init", "--bare", path(&target)?])?;

    std::fs::write(
        state.join("config.toml"),
        format!("server = {:?}\n", format!("http://{address}")),
    )?;
    std::fs::write(
        state.join("session.json"),
        r#"{"access_token":"cli-test-token","refresh_token":"test-refresh","expires_at":2000000000,"issuer":"https://accounts.clusterbase.ai"}"#,
    )?;

    let remote = format!("http://{address}/alice/source-project.git");
    let target_url = Url::from_file_path(&target)
        .map_err(|()| "temporary bare repository path is not absolute")?
        .to_string();
    let output = Command::new(env!("CARGO_BIN_EXE_forge"))
        .current_dir(&source)
        .env("FORGE_STATE_DIR", &state)
        .env_remove("FORGE_TOKEN")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", format!("url.{target_url}.insteadOf"))
        .env("GIT_CONFIG_VALUE_0", &remote)
        .args(["repo", "create", "source-project"])
        .output()?;
    assert!(
        output.status.success(),
        "forge repo create --source failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stderr).contains("cli-test-token"));
    assert_eq!(
        String::from_utf8(output.stdout)?,
        format!(
            "repository: {REPOSITORY_ID}\nremote: {remote}\nsource: {}\npushed: master\n",
            source.display()
        )
    );
    assert_eq!(
        git_output(&["-C", path(&source)?, "config", "--get", "remote.origin.url"])?,
        remote
    );
    assert_eq!(
        git_output(&["-C", path(&target)?, "rev-parse", "refs/heads/master"])?,
        git_output(&["-C", path(&source)?, "rev-parse", "HEAD"])?
    );
    assert_eq!(
        git_output(&[
            "-C",
            path(&source)?,
            "config",
            "--get",
            "branch.master.merge",
        ])?,
        "refs/heads/master"
    );
    Ok(())
}

async fn source_preflight_rejections(
    recorded: &Arc<tokio::sync::Mutex<Option<RecordedRequest>>>,
    address: std::net::SocketAddr,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    recorded.lock().await.take();
    let workspace = tempfile::tempdir()?;

    let unborn = workspace.path().join("unborn");
    git(&["init", "--initial-branch=main", path(&unborn)?])?;
    assert_source_rejected(address, &unborn, "read current commit")?;

    let detached = workspace.path().join("detached");
    initialize_source(&detached, "main")?;
    git(&["-C", path(&detached)?, "checkout", "--detach"])?;
    assert_source_rejected(address, &detached, "read current branch")?;

    let with_origin = workspace.path().join("with-origin");
    initialize_source(&with_origin, "main")?;
    git(&[
        "-C",
        path(&with_origin)?,
        "remote",
        "add",
        "origin",
        "https://existing.example.test/repository.git",
    ])?;
    assert_source_rejected(
        address,
        &with_origin,
        "already has a Git remote named origin",
    )?;

    let wrong_forge_origin = workspace.path().join("wrong-forge-origin");
    initialize_source(&wrong_forge_origin, "main")?;
    git(&[
        "-C",
        path(&wrong_forge_origin)?,
        "remote",
        "add",
        "origin",
        &format!("http://{address}/alice/other-project.git"),
    ])?;
    assert_source_rejected(
        address,
        &wrong_forge_origin,
        "already has a Git remote named origin",
    )?;

    assert!(
        recorded.lock().await.is_none(),
        "source preflight failure created a Forge repository"
    );
    Ok(())
}

fn assert_source_rejected(
    address: std::net::SocketAddr,
    source: &std::path::Path,
    expected_error: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let output = Command::new(env!("CARGO_BIN_EXE_forge"))
        .env("FORGE_TOKEN", "cli-test-token")
        .args([
            "repo",
            "create",
            "rejected-source",
            "--server",
            &format!("http://{address}"),
            "--source",
            path(source)?,
        ])
        .output()?;
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        stderr.contains(expected_error),
        "expected {expected_error:?}, got {stderr:?}"
    );
    Ok(())
}

fn git(arguments: &[&str]) -> Result<(), Box<dyn Error + Send + Sync>> {
    let output = Command::new("git").args(arguments).output()?;
    if !output.status.success() {
        return Err(format!("git failed: {}", String::from_utf8_lossy(&output.stderr)).into());
    }
    Ok(())
}

fn initialize_source(
    source: &std::path::Path,
    branch: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    git(&["init", &format!("--initial-branch={branch}"), path(source)?])?;
    git(&["-C", path(source)?, "config", "user.name", "Forge Test"])?;
    git(&[
        "-C",
        path(source)?,
        "config",
        "user.email",
        "forge@example.test",
    ])?;
    std::fs::write(source.join("README.md"), "# source project\n")?;
    git(&["-C", path(source)?, "add", "README.md"])?;
    git(&["-C", path(source)?, "commit", "-m", "Initial commit"])
}

fn git_output(arguments: &[&str]) -> Result<String, Box<dyn Error + Send + Sync>> {
    let output = Command::new("git").args(arguments).output()?;
    if !output.status.success() {
        return Err(format!("git failed: {}", String::from_utf8_lossy(&output.stderr)).into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn path(path: &std::path::Path) -> Result<&str, Box<dyn Error + Send + Sync>> {
    path.to_str().ok_or_else(|| "test path is not UTF-8".into())
}

async fn repository_check(
    recorded: &Arc<tokio::sync::Mutex<Option<RecordedCheckRequest>>>,
    address: std::net::SocketAddr,
    repair: bool,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let output = tokio::task::spawn_blocking(move || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_forge"));
        command.env("FORGE_TOKEN", "cli-test-token").args([
            "repo",
            "check",
            "--server",
            &format!("http://{address}"),
            "--repository",
            REPOSITORY_ID,
        ]);
        if repair {
            command.arg("--repair");
        }
        command.output()
    })
    .await??;
    assert!(
        output.status.success(),
        "forge repo check failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let suffix = if repair {
        "cache refresh attempted\n"
    } else {
        ""
    };
    assert_eq!(
        String::from_utf8(output.stdout)?,
        format!(
            "repository {REPOSITORY_ID}\nstatus healthy\nrefs 2\nobjects 7\nbytes 321\n{suffix}"
        )
    );
    let request = recorded
        .lock()
        .await
        .clone()
        .ok_or("CLI did not call repository integrity service")?;
    assert_eq!(request.authorization, "Bearer cli-test-token");
    assert_eq!(request.repository_id, REPOSITORY_ID);
    assert_eq!(request.repair_cache, repair);
    Ok(())
}

async fn publication_show(
    recorded: &Arc<tokio::sync::Mutex<Option<RecordedReceiptRequest>>>,
    address: std::net::SocketAddr,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let output = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_forge"))
            .env("FORGE_TOKEN", "cli-test-token")
            .args([
                "publication",
                "show",
                "--server",
                &format!("http://{address}"),
                "--repository",
                REPOSITORY_ID,
                IDEMPOTENCY_KEY,
            ])
            .output()
    })
    .await??;
    assert!(
        output.status.success(),
        "forge publication show failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout)?,
        format!(
            "receipt {IDEMPOTENCY_KEY}\nrepository {REPOSITORY_ID}\ngeneration 7\n\
             actor 40000000-0000-0000-0000-000000000151\n\
             published-at 1776000000\n\
             ref refs/heads/main create 1515151515151515151515151515151515151515\n"
        )
    );
    let request = recorded
        .lock()
        .await
        .clone()
        .ok_or("CLI did not call publication receipt service")?;
    assert_eq!(request.authorization, "Bearer cli-test-token");
    assert_eq!(request.repository_id, REPOSITORY_ID);
    assert_eq!(request.receipt_id, IDEMPOTENCY_KEY);
    Ok(())
}

async fn service_unavailable(
    recorded: &Arc<tokio::sync::Mutex<Option<RecordedRequest>>>,
    unavailable: &AtomicBool,
    address: std::net::SocketAddr,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    recorded.lock().await.take();
    unavailable.store(true, Ordering::Relaxed);
    let workspace = tempfile::tempdir()?;
    let source = workspace.path().join("source");
    initialize_source(&source, "main")?;
    let output = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_forge"))
            .current_dir(source)
            .env("FORGE_TOKEN", "cli-test-token")
            .args([
                "repo",
                "create",
                "project",
                "--server",
                &format!("http://{address}"),
                "--idempotency-key",
                IDEMPOTENCY_KEY,
            ])
            .output()
    })
    .await??;
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains(&format!("retry with --idempotency-key {IDEMPOTENCY_KEY}")));
    assert!(!stderr.contains("cli-test-token"));
    Ok(())
}

#[test]
fn repo_create_rejects_plaintext_non_loopback_servers() -> Result<(), Box<dyn Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_forge"))
        .env("FORGE_TOKEN", "cli-test-token")
        .args([
            "repo",
            "create",
            "project",
            "--server",
            "http://0.0.0.0:1",
            "--idempotency-key",
            IDEMPOTENCY_KEY,
        ])
        .output()?;
    assert!(!output.status.success());
    assert!(
        String::from_utf8(output.stderr)?
            .contains("plaintext control API is limited to loopback servers")
    );
    Ok(())
}

#[test]
fn repo_create_source_rejects_server_credentials_before_persisting_origin()
-> Result<(), Box<dyn Error + Send + Sync>> {
    let workspace = tempfile::tempdir()?;
    let source = workspace.path().join("source");
    initialize_source(&source, "main")?;
    let output = Command::new(env!("CARGO_BIN_EXE_forge"))
        .env("FORGE_TOKEN", "cli-test-token")
        .args([
            "repo",
            "create",
            "project",
            "--server",
            "https://user:secret@127.0.0.1:1",
            "--source",
            path(&source)?,
        ])
        .output()?;

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("must not include credentials"));
    assert!(
        !Command::new("git")
            .args(["-C", path(&source)?, "config", "--get", "remote.origin.url"])
            .status()?
            .success()
    );
    Ok(())
}

#[test]
fn repo_create_rejects_noncanonical_names_before_authentication() -> Result<(), Box<dyn Error>> {
    for name in ["../Project", "project.git"] {
        let output = Command::new(env!("CARGO_BIN_EXE_forge"))
            .env_remove("FORGE_TOKEN")
            .env("FORGE_STATE_DIR", "/path/that/does/not/exist")
            .args([
                "repo",
                "create",
                name,
                "--server",
                "https://forge.example.test",
            ])
            .output()?;
        assert!(!output.status.success(), "{name}");
        assert!(
            String::from_utf8(output.stderr)?.contains("repository name must start and end"),
            "{name}"
        );
    }
    Ok(())
}

#[test]
fn repo_check_rejects_an_invalid_configured_ca_before_connecting() -> Result<(), Box<dyn Error>> {
    let state = tempfile::tempdir()?;
    let invalid_ca = state.path().join("invalid-ca.pem");
    std::fs::write(&invalid_ca, "not a certificate")?;
    std::fs::write(
        state.path().join("config.toml"),
        format!("[auth]\nissuer = \"https://accounts.clusterbase.ai\"\nca_cert = {invalid_ca:?}\n"),
    )?;
    std::fs::write(
        state.path().join("session.json"),
        r#"{"access_token":"cli-test-token","refresh_token":"test-refresh","expires_at":2000000000,"issuer":"https://accounts.clusterbase.ai"}"#,
    )?;

    let output = Command::new(env!("CARGO_BIN_EXE_forge"))
        .env("FORGE_STATE_DIR", state.path())
        .env_remove("FORGE_AUTH_ISSUER")
        .env_remove("FORGE_TOKEN")
        .env_remove("SSL_CERT_FILE")
        .args([
            "repo",
            "check",
            "--server",
            "https://127.0.0.1:1",
            "--repository",
            REPOSITORY_ID,
        ])
        .output()?;

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        stderr.contains("Forge CA contains no certificates"),
        "unexpected error: {stderr}"
    );
    Ok(())
}
