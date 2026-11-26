//! Public CLI health-check behavior.

use std::{
    error::Error,
    ffi::OsString,
    io,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use axum::{Router, http::StatusCode, routing::get};
use base64 as _;
use chrono as _;
use clap as _;
use forge_core as _;
use forge_objects as _;
use forge_protocol as _;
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
use tonic as _;
use ureq as _;
use url as _;
use uuid as _;
use webbrowser as _;

#[test]
fn health_command_checks_a_real_server() -> Result<(), Box<dyn Error>> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            let (shutdown_tx, shutdown_rx) = oneshot::channel();
            let unhealthy = Arc::new(AtomicBool::new(false));
            let handler_unhealthy = Arc::clone(&unhealthy);
            let app = Router::new().route(
                "/health",
                get(move || {
                    let status = if handler_unhealthy.load(Ordering::Relaxed) {
                        StatusCode::NOT_FOUND
                    } else {
                        StatusCode::OK
                    };
                    async move { (status, "health") }
                }),
            );
            let server = tokio::spawn(async move {
                axum::serve(listener, app)
                    .with_graceful_shutdown(async move {
                        drop(shutdown_rx.await);
                    })
                    .await
            });

            let mut output = Vec::new();
            let args = [
                OsString::from("forge"),
                OsString::from("health"),
                OsString::from(format!("http://{address}")),
            ];
            forge_cli::run(args, &mut output).await?;
            assert_eq!(output, b"healthy\n");

            unhealthy.store(true, Ordering::Relaxed);
            let mut error_output = Vec::new();
            let error_args = [
                OsString::from("forge"),
                OsString::from("health"),
                OsString::from(format!("http://{address}")),
            ];
            let Err(error) = forge_cli::run(error_args, &mut error_output).await else {
                return Err(io::Error::other("non-200 health response was accepted").into());
            };
            assert_eq!(
                error.to_string(),
                "Forge health check returned 404 Not Found"
            );
            assert!(error_output.is_empty());

            shutdown_tx
                .send(())
                .map_err(|()| io::Error::other("server stopped before shutdown"))?;
            server.await??;
            Ok(())
        })
}

#[test]
fn health_command_rejects_a_relative_server_url() -> Result<(), Box<dyn Error>> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let mut output = Vec::new();
            let args = [
                OsString::from("forge"),
                OsString::from("health"),
                OsString::from("not-a-server"),
            ];

            let result = forge_cli::run(args, &mut output).await;
            assert!(result.is_err());
            assert!(output.is_empty());
            Ok(())
        })
}

#[test]
fn health_command_uses_the_configured_ca_for_https() -> Result<(), Box<dyn Error>> {
    let state = tempfile::tempdir()?;
    let invalid_ca = state.path().join("invalid-ca.pem");
    std::fs::write(&invalid_ca, "not a certificate")?;
    std::fs::write(
        state.path().join("config.toml"),
        format!("[auth]\nca_cert = {invalid_ca:?}\n"),
    )?;
    let output = Command::new(env!("CARGO_BIN_EXE_forge"))
        .env("FORGE_STATE_DIR", state.path())
        .env_remove("SSL_CERT_FILE")
        .args(["health", "https://forge.example.test"])
        .output()?;

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("Forge CA"), "unexpected stderr: {stderr}");
    assert!(output.stdout.is_empty());
    Ok(())
}

#[test]
fn plaintext_loopback_health_does_not_load_the_https_ca() -> Result<(), Box<dyn Error>> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            let (shutdown_tx, shutdown_rx) = oneshot::channel();
            let server = tokio::spawn(async move {
                axum::serve(
                    listener,
                    Router::new().route("/health", get(|| async { "ok" })),
                )
                .with_graceful_shutdown(async move {
                    drop(shutdown_rx.await);
                })
                .await
            });
            let state = tempfile::tempdir()?;
            let invalid_ca = state.path().join("invalid-ca.pem");
            std::fs::write(&invalid_ca, "not a certificate")?;
            std::fs::write(
                state.path().join("config.toml"),
                format!("[auth]\nca_cert = {invalid_ca:?}\n"),
            )?;
            let process = Command::new(env!("CARGO_BIN_EXE_forge"))
                .env("FORGE_STATE_DIR", state.path())
                .env_remove("SSL_CERT_FILE")
                .args(["health", &format!("http://{address}")])
                .output()?;

            assert!(
                process.status.success(),
                "plaintext health failed: {}",
                String::from_utf8_lossy(&process.stderr)
            );
            assert_eq!(process.stdout, b"healthy\n");
            let _shutdown_result = shutdown_tx.send(());
            server.await??;
            Ok(())
        })
}
