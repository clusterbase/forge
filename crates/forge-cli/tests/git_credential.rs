//! Public Git credential-helper behavior over a real Forge control transport.

use std::{
    error::Error,
    io::{self, Write as _},
    process::{Command, Stdio},
    sync::Arc,
};

use axum::Router;
use base64 as _;
use clap as _;
use forge_cli as _;
use forge_core as _;
use forge_objects as _;
use forge_protocol::v1::{
    CheckRepositoryRequest, CheckRepositoryResponse, CreateRepositoryRequest,
    CreateRepositoryResponse, GetPublicationReceiptRequest, GetPublicationReceiptResponse,
    GetRepositoryEventCheckpointRequest, GetRepositoryEventCheckpointResponse,
    GetRepositoryRequest, GetRepositoryResponse, IssueGitCredentialRequest,
    IssueGitCredentialResponse, ListBranchesRequest, ListBranchesResponse, ListRepositoriesRequest,
    ListRepositoriesResponse, ListRepositoryAuditEventsRequest, ListRepositoryAuditEventsResponse,
    SetProtectedRefRequest, SetProtectedRefResponse,
    repository_service_server::{RepositoryService, RepositoryServiceServer},
};
use getrandom as _;
use home as _;
use http_body_util as _;
use hyper as _;
use hyper_util as _;
use jiff as _;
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

#[derive(Clone, Default)]
struct CredentialService {
    request: Arc<tokio::sync::Mutex<Option<(String, IssueGitCredentialRequest)>>>,
}

#[tonic::async_trait]
impl RepositoryService for CredentialService {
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
        _request: Request<ListBranchesRequest>,
    ) -> Result<Response<ListBranchesResponse>, Status> {
        Err(Status::unimplemented("unused in this test"))
    }

    async fn list_repository_audit_events(
        &self,
        _request: Request<ListRepositoryAuditEventsRequest>,
    ) -> Result<Response<ListRepositoryAuditEventsResponse>, Status> {
        Err(Status::unimplemented("unused in this test"))
    }

    async fn get_repository_event_checkpoint(
        &self,
        _request: Request<GetRepositoryEventCheckpointRequest>,
    ) -> Result<Response<GetRepositoryEventCheckpointResponse>, Status> {
        Err(Status::unimplemented("unused in this test"))
    }

    async fn watch_repository_events(
        &self,
        _request: Request<forge_protocol::v1::WatchRepositoryEventsRequest>,
    ) -> Result<Response<Self::WatchRepositoryEventsStream>, Status> {
        Err(Status::unimplemented("unused in this test"))
    }

    async fn set_protected_ref(
        &self,
        _request: Request<SetProtectedRefRequest>,
    ) -> Result<Response<SetProtectedRefResponse>, Status> {
        Err(Status::unimplemented("unused in this test"))
    }

    async fn issue_git_credential(
        &self,
        request: Request<IssueGitCredentialRequest>,
    ) -> Result<Response<IssueGitCredentialResponse>, Status> {
        let authorization = request
            .metadata()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| Status::unauthenticated("missing authorization"))?
            .to_owned();
        *self.request.lock().await = Some((authorization, request.into_inner()));
        Ok(Response::new(IssueGitCredentialResponse {
            token: "forge_git_test-secret".to_owned(),
            expires_at_unix_seconds: 2_000_000_000,
        }))
    }

    async fn create_repository(
        &self,
        _request: Request<CreateRepositoryRequest>,
    ) -> Result<Response<CreateRepositoryResponse>, Status> {
        Err(Status::unimplemented("unused in this test"))
    }

    async fn get_publication_receipt(
        &self,
        _request: Request<GetPublicationReceiptRequest>,
    ) -> Result<Response<GetPublicationReceiptResponse>, Status> {
        Err(Status::unimplemented("unused in this test"))
    }

    async fn check_repository(
        &self,
        _request: Request<CheckRepositoryRequest>,
    ) -> Result<Response<CheckRepositoryResponse>, Status> {
        Err(Status::unimplemented("unused in this test"))
    }
}

#[test]
fn helper_exchanges_the_saved_session_for_one_repository_credential()
-> Result<(), Box<dyn Error + Send + Sync>> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(helper_contract())
}

#[test]
fn setup_git_installs_a_host_and_path_scoped_helper() -> Result<(), Box<dyn Error>> {
    let state = tempfile::tempdir()?;
    let global_config = state.path().join("gitconfig");
    let output = Command::new(env!("CARGO_BIN_EXE_forge"))
        .env("FORGE_STATE_DIR", state.path())
        .env("GIT_CONFIG_GLOBAL", &global_config)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "auth",
            "setup-git",
            "--server",
            "https://forge.example.test",
        ])
        .output()?;
    assert!(
        output.status.success(),
        "setup-git failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout)?,
        "configured Git authentication for https://forge.example.test\n"
    );
    let helpers = git_config_values(
        &global_config,
        "credential.https://forge.example.test.helper",
    )?;
    assert_eq!(helpers.len(), 2);
    assert!(helpers[0].is_empty());
    assert!(helpers[1].contains(" auth git-credential"));
    assert_eq!(
        git_config_values(
            &global_config,
            "credential.https://forge.example.test.useHttpPath",
        )?,
        vec!["true"]
    );
    Ok(())
}

fn git_config_values(path: &std::path::Path, key: &str) -> Result<Vec<String>, Box<dyn Error>> {
    let output = Command::new("git")
        .args(["config", "--file"])
        .arg(path)
        .args(["--get-all", key])
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "git config failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?
        .lines()
        .map(str::to_owned)
        .collect())
}

async fn helper_contract() -> Result<(), Box<dyn Error + Send + Sync>> {
    let service = CredentialService::default();
    let recorded = Arc::clone(&service.request);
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
    let state = tempfile::tempdir()?;
    std::fs::write(
        state.path().join("session.json"),
        r#"{"access_token":"control-secret","refresh_token":"test-refresh","expires_at":2000000000,"issuer":"https://accounts.clusterbase.ai","client_id":"cluster-forge","audience":"agent-api"}"#,
    )?;
    let executable = env!("CARGO_BIN_EXE_forge");
    let state_path = state.path().to_owned();
    let helper = tokio::task::spawn_blocking(move || {
        let mut child = Command::new(executable)
            .env_remove("FORGE_TOKEN")
            .env("FORGE_STATE_DIR", state_path)
            .args(["auth", "git-credential", "get"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("helper stdin was unavailable"))?
            .write_all(
                format!("protocol=http\nhost={address}\npath=/alice/project.git/\n\n").as_bytes(),
            )?;
        child.wait_with_output()
    })
    .await??;
    assert!(
        helper.status.success(),
        "credential helper failed: {}",
        String::from_utf8_lossy(&helper.stderr)
    );
    assert_eq!(
        String::from_utf8(helper.stdout)?,
        "username=forge\npassword=forge_git_test-secret\n\n"
    );
    assert!(!String::from_utf8(helper.stderr)?.contains("control-secret"));
    let (authorization, request) = recorded
        .lock()
        .await
        .clone()
        .ok_or("credential service was not called")?;
    assert_eq!(authorization, "Bearer control-secret");
    assert_eq!(request.owner, "alice");
    assert_eq!(request.name, "project");

    let _shutdown_result = shutdown_tx.send(());
    server.await??;
    Ok(())
}

#[test]
fn setup_git_uses_the_guest_launcher_and_endpoint() -> Result<(), Box<dyn Error>> {
    let state = tempfile::tempdir()?;
    let global_config = state.path().join("gitconfig");
    let launcher = state.path().join("guest bin/forge");
    let output = Command::new(env!("CARGO_BIN_EXE_forge"))
        .env("FORGE_STATE_DIR", state.path())
        .env("GIT_CONFIG_GLOBAL", &global_config)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("FORGE_SERVER", "https://forge.example.test")
        .env("FORGE_CLI_LAUNCHER", &launcher)
        .args(["auth", "setup-git"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let helpers = git_config_values(
        &global_config,
        "credential.https://forge.example.test.helper",
    )?;
    assert_eq!(
        helpers,
        vec![
            String::new(),
            format!("!'{}' auth git-credential", launcher.display())
        ]
    );
    Ok(())
}
