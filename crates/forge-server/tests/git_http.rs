//! Smart-HTTP behavior against the real Git CLI.

mod support;

use reqwest as _;
use std::{
    error::Error,
    io,
    net::SocketAddr,
    process::{Command, Output},
    sync::Arc,
};

use crate::support::token::{TEST_AUDIENCE, UNREACHABLE_ISSUER};
use axum as _;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use forge_core::GitObjectId;
use forge_git as _;
use forge_postgres::migrate;
use forge_protocol as _;
use futures_util as _;
use getrandom as _;
use hmac as _;
use http_body_util::{BodyExt as _, Empty};
use hyper::{Request, StatusCode, body::Bytes, header};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use moka as _;
use prometheus_client as _;
use prost as _;
use serde_json as _;
use sha2::{Digest, Sha256};
use support::TestDatabase;
use tempfile as _;
use thiserror as _;
use tokio::{net::TcpListener, sync::oneshot};
use tonic as _;
use tonic_web as _;
use tracing as _;
use tracing_subscriber as _;
use url as _;
use uuid::Uuid;

const REPOSITORY_ID: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0121);
const ATTEMPT_ID: Uuid = Uuid::from_u128(0x2000_0000_0000_0000_0000_0000_0000_0121);
const SEGMENT_ID: Uuid = Uuid::from_u128(0x3000_0000_0000_0000_0000_0000_0000_0121);
const COMMIT_ID: GitObjectId = GitObjectId::from_sha1([0x11; 20]);
const OWNER: &str = "git-http-test";
const REPOSITORY_NAME: &str = "project";
const READ_AUTHORIZATION: &str = "Basic Zm9yZ2U6Zm9yZ2UtdGVzdC10b2tlbg==";
const WRITE_AUTHORIZATION: &str = "Basic Zm9yZ2U6Zm9yZ2Utd3JpdGUtdG9rZW4=";
const ACTOR_ID: Uuid = Uuid::from_u128(0x4000_0000_0000_0000_0000_0000_0000_0121);
const WRITER_ID: Uuid = Uuid::from_u128(0x4000_0000_0000_0000_0000_0000_0000_0122);

#[test]
fn authorized_real_git_reads_published_refs() -> Result<(), Box<dyn Error + Send + Sync>> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let mut database = TestDatabase::start(&[]).await?;
            migrate(database.client_mut()?).await?;
            seed_access(database.client()?).await?;
            let server_database = Arc::new(database.additional_client().await?);
            let publication_database = database.additional_client().await?;
            let cache = tempfile::tempdir()?;
            let reader = Arc::new(forge_server::ObjectReader::new(cache.path(), 1_024, 4_096)?);
            let authority = support::unused_authority()?;
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            let (shutdown_tx, shutdown_rx) = oneshot::channel();
            let server = tokio::spawn(forge_server::serve(
                listener,
                async move {
                    drop(shutdown_rx.await);
                },
                forge_server::ServerDependencies::new(
                    forge_server::Telemetry::install()?,
                    forge_server::ServerDatabases::new(server_database, publication_database),
                    authority,
                    reader,
                    support::control_authenticator(UNREACHABLE_ISSUER, TEST_AUDIENCE)?,
                    [7; 32],
                ),
            ));

            let output = ls_remote(address, "forge-test-token")?;
            assert!(
                output.status.success(),
                "git ls-remote failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                String::from_utf8(output.stdout)?,
                format!("{COMMIT_ID}\tHEAD\n{COMMIT_ID}\trefs/heads/main\n")
            );
            let client: Client<_, Empty<Bytes>> =
                Client::builder(TokioExecutor::new()).build_http();
            let request = Request::get(format!(
                "http://{address}/{OWNER}/{REPOSITORY_NAME}/info/refs?service=git-upload-pack"
            ))
            .header(header::AUTHORIZATION, READ_AUTHORIZATION)
            .body(Empty::new())?;
            let response = client.request(request).await?;
            assert_eq!(
                response.headers().get(header::CACHE_CONTROL),
                Some(&header::HeaderValue::from_static("no-cache"))
            );
            let _body = response.into_body().collect().await?;
            assert_receive_advertisement(address).await?;
            database
                .client()?
                .execute(
                    "UPDATE repositories SET default_ref_name = 'refs/heads/unborn' \
                     WHERE id = $1",
                    &[&REPOSITORY_ID],
                )
                .await?;
            let unborn_head = ls_remote(address, "forge-test-token")?;
            assert!(unborn_head.status.success());
            assert_eq!(
                String::from_utf8(unborn_head.stdout)?,
                format!("{COMMIT_ID}\trefs/heads/main\n")
            );
            let rejected = ls_remote(address, "wrong-token")?;
            assert!(!rejected.status.success());
            let _shutdown_result = shutdown_tx.send(());
            server.await??;
            database.close().await
        })
}

async fn assert_receive_advertisement(
    address: SocketAddr,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let client: Client<_, Empty<Bytes>> = Client::builder(TokioExecutor::new()).build_http();
    let url =
        format!("http://{address}/{OWNER}/{REPOSITORY_NAME}/info/refs?service=git-receive-pack");
    let read_request = Request::get(&url)
        .header(header::AUTHORIZATION, READ_AUTHORIZATION)
        .body(Empty::new())?;
    assert_eq!(
        client.request(read_request).await?.status(),
        StatusCode::UNAUTHORIZED
    );
    let write_request = Request::get(url)
        .header(header::AUTHORIZATION, WRITE_AUTHORIZATION)
        .body(Empty::new())?;
    let response = client.request(write_request).await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE),
        Some(&header::HeaderValue::from_static(
            "application/x-git-receive-pack-advertisement"
        ))
    );
    let body = response.into_body().collect().await?.to_bytes();
    assert!(
        body.windows(b"# service=git-receive-pack".len())
            .any(|part| part == b"# service=git-receive-pack")
    );
    Ok(())
}

fn ls_remote(address: SocketAddr, token: &str) -> io::Result<Output> {
    let authorization = STANDARD.encode(format!("forge:{token}"));
    Command::new("git")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "-c",
            "protocol.version=0",
            "-c",
            &format!("http.extraHeader=Authorization: Basic {authorization}"),
            "ls-remote",
            &format!("http://{address}/{OWNER}/{REPOSITORY_NAME}"),
        ])
        .output()
}

async fn seed_access(client: &tokio_postgres::Client) -> Result<(), tokio_postgres::Error> {
    client
        .execute(
            "INSERT INTO actors (id, kind, handle) VALUES \
             ($1, 'service', 'git-http-test'), ($2, 'service', 'git-http-writer')",
            &[&ACTOR_ID, &WRITER_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO repositories (id, object_format, owner_actor_id, name) \
             VALUES ($1, 'sha1', $2, $3)",
            &[&REPOSITORY_ID, &ACTOR_ID, &REPOSITORY_NAME],
        )
        .await?;
    client
        .execute(
            "INSERT INTO publication_attempts \
             (id, repository_id, state, upload_key_prefix, command_checksum, completed_at) \
             VALUES ($1, $2, 'published', 'git-http-test/', $3, CURRENT_TIMESTAMP)",
            &[&ATTEMPT_ID, &REPOSITORY_ID, &&[0_u8; 32][..]],
        )
        .await?;
    client
        .execute(
            "INSERT INTO publication_generations \
             (repository_id, generation, publication_attempt_id) VALUES ($1, 1, $2)",
            &[&REPOSITORY_ID, &ATTEMPT_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO segments \
             (repository_id, id, generation, publication_attempt_id, object_key, \
              format_version, byte_length, checksum) \
             VALUES ($1, $2, 1, $3, 'git-http-test/segment', 1, 1, $4)",
            &[&REPOSITORY_ID, &SEGMENT_ID, &ATTEMPT_ID, &&[0_u8; 32][..]],
        )
        .await?;
    client
        .execute(
            "INSERT INTO object_locations \
             (repository_id, object_format, object_id, segment_id, byte_offset, \
              byte_length, object_kind) \
             VALUES ($1, 'sha1', $2, $3, 0, 1, 'commit')",
            &[
                &REPOSITORY_ID,
                &COMMIT_ID.as_bytes().as_slice(),
                &SEGMENT_ID,
            ],
        )
        .await?;
    client
        .execute(
            "INSERT INTO repository_refs \
             (repository_id, name, object_format, object_id, generation) \
             VALUES ($1, 'refs/heads/main', 'sha1', $2, 1)",
            &[&REPOSITORY_ID, &COMMIT_ID.as_bytes().as_slice()],
        )
        .await?;
    seed_credentials(client).await
}

async fn seed_credentials(client: &tokio_postgres::Client) -> Result<(), tokio_postgres::Error> {
    let credential_id = Uuid::from_u128(0x5000_0000_0000_0000_0000_0000_0000_0121);
    let writer_credential_id = Uuid::from_u128(0x5000_0000_0000_0000_0000_0000_0000_0122);
    let digest: [u8; 32] = Sha256::digest(b"forge-test-token").into();
    let writer_digest: [u8; 32] = Sha256::digest(b"forge-write-token").into();
    client
        .execute(
            "INSERT INTO credentials \
             (id, actor_id, repository_id, token_digest, expires_at) \
             VALUES ($1, $2, $3, $4, CURRENT_TIMESTAMP + INTERVAL '5 minutes'), \
                    ($5, $6, $7, $8, CURRENT_TIMESTAMP + INTERVAL '5 minutes')",
            &[
                &credential_id,
                &ACTOR_ID,
                &REPOSITORY_ID,
                &digest.as_slice(),
                &writer_credential_id,
                &WRITER_ID,
                &REPOSITORY_ID,
                &writer_digest.as_slice(),
            ],
        )
        .await?;
    client
        .execute(
            "INSERT INTO repository_permissions (repository_id, actor_id, permission) \
             VALUES ($1, $2, 'read'), ($1, $3, 'write')",
            &[&REPOSITORY_ID, &ACTOR_ID, &WRITER_ID],
        )
        .await?;
    Ok(())
}
