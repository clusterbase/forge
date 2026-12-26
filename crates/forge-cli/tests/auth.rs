//! Public Forge authentication command behavior.

use std::{
    error::Error,
    io::{BufRead, BufReader, Read, Write},
    process::{Child, Command, Output, Stdio},
    time::Duration,
};

use axum::{Router, routing::post};
use base64 as _;
use clap as _;
use forge_cli as _;
use forge_core as _;
use forge_objects as _;
use forge_protocol as _;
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
use tokio as _;
use toml_edit as _;
use tonic as _;
use ureq as _;
use url as _;
use uuid as _;
use webbrowser as _;

#[derive(Clone, Default)]
struct ActorHandleService;

#[tonic::async_trait]
impl forge_protocol::v1::actor_service_server::ActorService for ActorHandleService {
    async fn set_handle(
        &self,
        request: tonic::Request<forge_protocol::v1::SetActorHandleRequest>,
    ) -> Result<tonic::Response<forge_protocol::v1::SetActorHandleResponse>, tonic::Status> {
        let authorization = request
            .metadata()
            .get("authorization")
            .and_then(|value| value.to_str().ok());
        if authorization != Some("Bearer actor-handle-token") {
            return Err(tonic::Status::unauthenticated("missing token"));
        }
        let handle = request.into_inner().handle;
        Ok(tonic::Response::new(
            forge_protocol::v1::SetActorHandleResponse {
                actor: Some(forge_protocol::v1::Actor {
                    actor_id: "40000000-0000-0000-0000-000000000141".to_owned(),
                    handle,
                }),
            },
        ))
    }
}

#[test]
fn auth_handle_claims_the_canonical_public_name() -> Result<(), Box<dyn Error + Send + Sync>> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let app = Router::new().merge(
                tonic::service::Routes::new(
                    forge_protocol::v1::actor_service_server::ActorServiceServer::new(
                        ActorHandleService,
                    ),
                )
                .into_axum_router(),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(async move {
                axum::serve(listener, app)
                    .with_graceful_shutdown(async move { drop(shutdown_rx.await) })
                    .await
            });
            let state = tempfile::tempdir()?;
            let output = Command::new(env!("CARGO_BIN_EXE_forge"))
                .env("FORGE_STATE_DIR", state.path())
                .env("FORGE_TOKEN", "actor-handle-token")
                .args([
                    "auth",
                    "handle",
                    "peteskiis",
                    "--server",
                    &format!("http://{address}"),
                ])
                .output()?;
            assert_command_succeeded("forge auth handle", &output);
            assert_eq!(output.stdout, b"handle peteskiis\n");
            assert!(!String::from_utf8_lossy(&output.stderr).contains("actor-handle-token"));

            let _shutdown_result = shutdown_tx.send(());
            server.await??;
            Ok::<_, Box<dyn Error + Send + Sync>>(())
        })
}

fn complete_fragmented_callback(
    child: &mut Child,
    callback_url: &url::Url,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let result = (|| {
        let host = callback_url.host_str().ok_or("callback URL has no host")?;
        let port = callback_url.port().ok_or("callback URL has no port")?;
        let mut callback = std::net::TcpStream::connect((host, port))?;
        callback.set_read_timeout(Some(Duration::from_secs(2)))?;
        callback.write_all(b"GET ")?;
        callback.flush()?;
        std::thread::sleep(Duration::from_millis(25));
        let target = callback_url[url::Position::BeforePath..].to_owned();
        callback.write_all(
            format!("{target} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )?;
        let mut response = String::new();
        callback.read_to_string(&mut response)?;
        if !response.starts_with("HTTP/1.1 200") {
            return Err(format!("fragmented callback failed: {response}").into());
        }
        Ok(())
    })();
    if result.is_err() {
        let _kill_result = child.kill();
        let _wait_result = child.wait();
    }
    result
}

fn assert_command_succeeded(label: &str, output: &Output) {
    assert!(
        output.status.success(),
        "{label} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn auth_status_reports_a_clean_machine_as_logged_out() -> Result<(), Box<dyn Error>> {
    let state = tempfile::tempdir()?;
    let output = Command::new(env!("CARGO_BIN_EXE_forge"))
        .env("FORGE_STATE_DIR", state.path())
        .args(["auth", "status"])
        .output()?;

    assert!(
        output.status.success(),
        "forge auth status failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"not logged in\n");
    assert!(output.stderr.is_empty());
    Ok(())
}

#[test]
fn auth_status_redacts_tokens_and_logout_removes_the_session() -> Result<(), Box<dyn Error>> {
    let state = tempfile::tempdir()?;
    std::fs::write(
        state.path().join("session.json"),
        r#"{"access_token":"secret-access","refresh_token":"secret-refresh","expires_at":2000000000,"issuer":"https://accounts.clusterbase.ai","client_id":"cluster-forge","audience":"agent-api"}"#,
    )?;

    let status = Command::new(env!("CARGO_BIN_EXE_forge"))
        .env("FORGE_STATE_DIR", state.path())
        .args(["auth", "status"])
        .output()?;
    assert!(
        status.status.success(),
        "forge auth status failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    assert_eq!(
        status.stdout,
        b"logged in\nissuer https://accounts.clusterbase.ai\nexpires-at 2000000000\n"
    );
    let status_text = String::from_utf8(status.stdout)?;
    assert!(!status_text.contains("secret-access"));
    assert!(!status_text.contains("secret-refresh"));

    let logout = Command::new(env!("CARGO_BIN_EXE_forge"))
        .env("FORGE_STATE_DIR", state.path())
        .args(["auth", "logout"])
        .output()?;
    assert!(
        logout.status.success(),
        "forge auth logout failed: {}",
        String::from_utf8_lossy(&logout.stderr)
    );
    assert_eq!(logout.stdout, b"logged out\n");
    assert!(!state.path().join("session.json").exists());
    Ok(())
}

#[test]
fn auth_status_refreshes_and_persists_an_expired_session()
-> Result<(), Box<dyn Error + Send + Sync>> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            let issuer = format!("http://{address}");
            let app = Router::new().route(
                "/oauth2/token",
                post(|| async {
                    r#"{"access_token":"fresh-access","refresh_token":"rotated-refresh","expires_in":3600}"#
                }),
            );
            let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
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
                serde_json::to_vec(&serde_json::json!({
                    "access_token": "expired-access",
                    "refresh_token": "old-refresh",
                    "expires_at": 1,
                    "issuer": issuer,
                    "client_id": "cluster-forge",
                    "audience": "agent-api"
                }))?,
            )?;
            let state_path = state.path().to_owned();
            let issuer_for_command = issuer.clone();
            let output = tokio::task::spawn_blocking(move || {
                Command::new(env!("CARGO_BIN_EXE_forge"))
                    .env("FORGE_STATE_DIR", state_path)
                    .env("FORGE_AUTH_ISSUER", issuer_for_command)
                    .args(["auth", "status"])
                    .output()
            })
            .await??;

            assert!(
                output.status.success(),
                "forge auth status failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let saved: serde_json::Value =
                serde_json::from_slice(&std::fs::read(state.path().join("session.json"))?)?;
            assert_eq!(saved["access_token"], "fresh-access");
            assert_eq!(saved["refresh_token"], "rotated-refresh");
            assert!(saved["expires_at"].as_u64().is_some_and(|value| value > 1));
            let stdout = String::from_utf8(output.stdout)?;
            assert!(stdout.contains(&format!("issuer {issuer}\n")));
            assert!(!stdout.contains("fresh-access"));
            assert!(!stdout.contains("rotated-refresh"));

            let _shutdown_result = shutdown_tx.send(());
            server.await??;
            Ok(())
        })
}

#[test]
fn auth_login_device_saves_a_refreshable_session() -> Result<(), Box<dyn Error + Send + Sync>> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            let issuer = format!("http://{address}/realms/forge");
            let app = Router::new()
                .route(
                    "/realms/forge/protocol/openid-connect/auth/device",
                    post(|body: String| async move {
                        let form = url::form_urlencoded::parse(body.as_bytes()).collect::<std::collections::HashMap<_,_>>();
                        assert_eq!(form["client_id"], "forge-cli");
                        assert_eq!(form["audience"], "forge-api");
                        assert_eq!(form["code_challenge_method"], "S256");
                        assert_eq!(form["code_challenge"].len(), 43);
                        r#"{"device_code":"pending-secret","user_code":"ABCD-EFGH","verification_uri":"https://accounts.example/device","verification_uri_complete":"https://accounts.example/device?user_code=ABCD-EFGH","expires_in":300,"interval":0}"#
                    }),
                )
                .route(
                    "/realms/forge/protocol/openid-connect/token",
                    post(|body: String| async move {
                        let form = url::form_urlencoded::parse(body.as_bytes()).collect::<std::collections::HashMap<_,_>>();
                        assert_eq!(form["client_id"], "forge-cli");
                        assert_eq!(form["code_verifier"].len(), 43);
                        r#"{"access_token":"device-access","refresh_token":"device-refresh","expires_in":3600}"#
                    }),
                );
            let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(async move {
                axum::serve(listener, app)
                    .with_graceful_shutdown(async move {
                        drop(shutdown_rx.await);
                    })
                    .await
            });

            let state = tempfile::tempdir()?;
            std::fs::write(
                state.path().join("config.toml"),
                include_str!("../../../deploy/local/config.toml")
                    .replace("http://localhost:8081/realms/forge", &issuer),
            )?;
            let state_path = state.path().to_owned();
            let output = tokio::task::spawn_blocking(move || {
                Command::new(env!("CARGO_BIN_EXE_forge"))
                    .env("FORGE_STATE_DIR", state_path)
                    .env_remove("FORGE_AUTH_ISSUER")
                    .args(["auth", "login", "--device"])
                    .output()
            })
            .await??;

            assert!(
                output.status.success(),
                "forge auth login failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(output.stdout, b"logged in\n");
            let instructions = String::from_utf8(output.stderr)?;
            assert!(instructions.contains("ABCD-EFGH"));
            assert!(instructions.contains("https://accounts.example/device"));
            assert!(!instructions.contains("pending-secret"));
            assert!(!instructions.contains("device-access"));
            assert!(!instructions.contains("device-refresh"));
            let saved: serde_json::Value =
                serde_json::from_slice(&std::fs::read(state.path().join("session.json"))?)?;
            assert_eq!(saved["client_id"], "forge-cli");
            assert_eq!(saved["audience"], "forge-api");
            assert_eq!(saved["access_token"], "device-access");
            assert_eq!(saved["refresh_token"], "device-refresh");

            let _shutdown_result = shutdown_tx.send(());
            server.await??;
            Ok(())
        })
}

#[test]
fn explicit_browser_login_completes_the_pkce_callback() -> Result<(), Box<dyn Error + Send + Sync>>
{
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            let issuer = format!("http://{address}");
            let app = Router::new().route(
                "/oauth2/token",
                post(|| async {
                    r#"{"access_token":"browser-access","refresh_token":"browser-refresh","expires_in":3600}"#
                }),
            );
            let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(async move {
                axum::serve(listener, app)
                    .with_graceful_shutdown(async move {
                        drop(shutdown_rx.await);
                    })
                    .await
            });

            let state = tempfile::tempdir()?;
            let state_path = state.path().to_owned();
            let result = tokio::task::spawn_blocking(move || {
                let mut child = Command::new(env!("CARGO_BIN_EXE_forge"))
                    .env("FORGE_STATE_DIR", state_path)
                    .env("FORGE_AUTH_ISSUER", issuer)
                    .env("BROWSER", "/definitely/missing-forge-browser")
                    .args(["auth", "login", "--browser"])
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()?;
                let stderr = child.stderr.take().ok_or("missing child stderr")?;
                let mut diagnostics = String::new();
                let mut authorization_url = None;
                for line in BufReader::new(stderr).lines() {
                    let line = line?;
                    diagnostics.push_str(&line);
                    diagnostics.push('\n');
                    if line.trim_start().starts_with("http://") {
                        authorization_url = Some(url::Url::parse(line.trim())?);
                        break;
                    }
                }
                let authorization_url = authorization_url.ok_or("login did not print its URL")?;
                let query = |name: &str| {
                    authorization_url
                        .query_pairs()
                        .find(|(key, _)| key == name)
                        .map(|(_, value)| value.into_owned())
                };
                let redirect_uri = query("redirect_uri").ok_or("missing redirect URI")?;
                let state = query("state").ok_or("missing OAuth state")?;
                let callback_url =
                    url::Url::parse(&format!("{redirect_uri}?code=test-code&state={state}"))?;
                complete_fragmented_callback(&mut child, &callback_url)?;

                let mut stdout = Vec::new();
                child
                    .stdout
                    .take()
                    .ok_or("missing child stdout")?
                    .read_to_end(&mut stdout)?;
                let status = child.wait()?;
                Ok::<_, Box<dyn Error + Send + Sync>>((status, stdout, diagnostics))
            })
            .await??;

            assert!(result.0.success(), "forge auth login failed: {}", result.2);
            assert_eq!(result.1, b"logged in\n");
            let saved: serde_json::Value =
                serde_json::from_slice(&std::fs::read(state.path().join("session.json"))?)?;
            assert_eq!(saved["access_token"], "browser-access");
            assert_eq!(saved["refresh_token"], "browser-refresh");

            let _shutdown_result = shutdown_tx.send(());
            server.await??;
            Ok(())
        })
}

#[test]
fn auth_login_will_not_replace_a_session_noninteractively() -> Result<(), Box<dyn Error>> {
    let state = tempfile::tempdir()?;
    let original = r#"{"access_token":"original-access","refresh_token":"original-refresh","expires_at":2000000000,"issuer":"https://accounts.clusterbase.ai","client_id":"cluster-forge","audience":"agent-api"}"#;
    std::fs::write(state.path().join("session.json"), original)?;

    let output = Command::new(env!("CARGO_BIN_EXE_forge"))
        .env("FORGE_STATE_DIR", state.path())
        .args(["auth", "login", "--device", "--replace-session"])
        .stdin(Stdio::null())
        .output()?;

    assert!(!output.status.success());
    assert!(
        String::from_utf8(output.stderr)?.contains(
            "refusing to replace the saved Forge session without an interactive terminal"
        )
    );
    assert_eq!(
        std::fs::read_to_string(state.path().join("session.json"))?,
        original
    );
    Ok(())
}

#[test]
fn auth_login_reads_the_ca_path_from_config() -> Result<(), Box<dyn Error>> {
    let state = tempfile::tempdir()?;
    let invalid_ca = state.path().join("invalid-ca.pem");
    std::fs::write(&invalid_ca, "not a certificate")?;
    std::fs::write(
        state.path().join("config.toml"),
        format!("[auth]\nissuer = \"http://127.0.0.1:1\"\nca_cert = {invalid_ca:?}\n"),
    )?;

    let output = Command::new(env!("CARGO_BIN_EXE_forge"))
        .env("FORGE_STATE_DIR", state.path())
        .env_remove("FORGE_AUTH_ISSUER")
        .env_remove("SSL_CERT_FILE")
        .args(["auth", "login", "--device"])
        .output()?;

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        stderr.contains("contains no certificates"),
        "unexpected error: {stderr}"
    );
    Ok(())
}

#[test]
fn logout_waits_for_refresh_and_removes_the_refreshed_session()
-> Result<(), Box<dyn Error + Send + Sync>> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            let issuer = format!("http://{address}");
            let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
            let release = std::sync::Arc::new(tokio::sync::Notify::new());
            let handler_release = std::sync::Arc::clone(&release);
            let app = Router::new().route(
                "/oauth2/token",
                post(move || {
                    let request_tx = request_tx.clone();
                    let release = std::sync::Arc::clone(&handler_release);
                    async move {
                        let _send_result = request_tx.send(());
                        release.notified().await;
                        r#"{"access_token":"fresh-access","refresh_token":"rotated-refresh","expires_in":3600}"#
                    }
                }),
            );
            let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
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
                serde_json::to_vec(&serde_json::json!({
                    "access_token": "expired-access",
                    "refresh_token": "old-refresh",
                    "expires_at": 1,
                    "issuer": issuer,
                    "client_id": "cluster-forge",
                    "audience": "agent-api"
                }))?,
            )?;
            let refresh_state = state.path().to_owned();
            let refresh_issuer = issuer.clone();
            let refresh = tokio::task::spawn_blocking(move || {
                Command::new(env!("CARGO_BIN_EXE_forge"))
                    .env("FORGE_STATE_DIR", refresh_state)
                    .env("FORGE_AUTH_ISSUER", refresh_issuer)
                    .args(["auth", "status"])
                    .output()
            });
            tokio::time::timeout(Duration::from_secs(2), request_rx.recv())
                .await?
                .ok_or("refresh request signal closed")?;

            let logout_state = state.path().to_owned();
            let mut logout = tokio::task::spawn_blocking(move || {
                Command::new(env!("CARGO_BIN_EXE_forge"))
                    .env("FORGE_STATE_DIR", logout_state)
                    .args(["auth", "logout"])
                    .output()
            });
            let early_logout = tokio::time::timeout(Duration::from_millis(250), &mut logout).await;
            release.notify_one();

            let refresh_output = refresh.await??;
            let logout_finished_early = early_logout.is_ok();
            let logout_output = match early_logout {
                Ok(output) => output??,
                Err(_) => logout.await??,
            };
            assert_command_succeeded("refresh", &refresh_output);
            assert_command_succeeded("logout", &logout_output);
            assert!(!logout_finished_early, "logout bypassed the refresh lock");
            assert!(!state.path().join("session.json").exists());

            let _shutdown_result = shutdown_tx.send(());
            server.await??;
            Ok(())
        })
}

#[test]
fn auth_status_reports_supplied_credentials_without_exposing_them() -> Result<(), Box<dyn Error>> {
    let state = tempfile::tempdir()?;
    let output = Command::new(env!("CARGO_BIN_EXE_forge"))
        .env("FORGE_STATE_DIR", state.path())
        .env("FORGE_TOKEN", "private-managed-token")
        .args(["auth", "status"])
        .output()?;
    assert!(output.status.success());
    assert_eq!(output.stdout, b"using environment credential\n");
    assert!(!String::from_utf8_lossy(&output.stderr).contains("private-managed-token"));
    Ok(())
}

#[test]
fn changed_oauth_profile_requires_login_before_reuse_or_refresh() -> Result<(), Box<dyn Error>> {
    let state = tempfile::tempdir()?;
    let issuer = "http://127.0.0.1:1/realms/forge";
    for expires_at in [1, 2_000_000_000] {
        let session = serde_json::json!({
            "access_token":"test-access", "refresh_token":"test-refresh",
            "issuer":issuer, "expires_at":expires_at, "client_id":"forge-cli", "audience":"forge-api"
        });
        std::fs::write(
            state.path().join("session.json"),
            serde_json::to_vec(&session)?,
        )?;
        for (client, audience) in [("other", "forge-api"), ("forge-cli", "other")] {
            std::fs::write(
                state.path().join("config.toml"),
                format!("[auth]\nissuer={issuer:?}\nclient_id={client:?}\naudience={audience:?}\n"),
            )?;
            let output = Command::new(env!("CARGO_BIN_EXE_forge"))
                .env("FORGE_STATE_DIR", state.path())
                .env_remove("FORGE_AUTH_ISSUER")
                .env_remove("FORGE_TOKEN")
                .args(["auth", "status"])
                .output()?;
            assert!(!output.status.success());
            assert!(String::from_utf8(output.stderr)?.contains("OAuth profile changed"));
        }
    }
    Ok(())
}
