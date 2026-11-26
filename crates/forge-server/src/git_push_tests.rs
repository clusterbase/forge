use std::{
    error::Error,
    fs,
    process::{Command, Stdio},
    sync::Arc,
};

use forge_postgres::{find_publication_receipt, load_published_ref_snapshot, migrate};
use http_body_util::{BodyExt, Empty, Full};
use hyper::{Request, StatusCode, body::Bytes, header};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use sha2::{Digest, Sha256};
use tokio::{io::AsyncWriteExt, net::TcpStream};
use tokio::{net::TcpListener, sync::oneshot};
use uuid::Uuid;

use super::{
    ObjectReader, ServerDatabases, ServerDependencies, Telemetry, serve_with_store,
    test_store::MemoryStore,
};
use crate::support::TestDatabase;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

mod body_limits;

const REPOSITORY_ID: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0131);
const ACTOR_ID: Uuid = Uuid::from_u128(0x4000_0000_0000_0000_0000_0000_0000_0131);

#[test]
fn authorized_real_git_pushes_streamed_initial_and_atomic_updates() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(push_contract())
}

async fn push_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository_and_access(database.client()?).await?;
    let authority = Arc::new(MemoryStore::failing_first_create());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let cache = tempfile::tempdir()?;
    let reader = Arc::new(ObjectReader::new(cache.path(), 1_024, 4_096)?);
    let server_database = Arc::new(database.additional_client().await?);
    let publication_database = database.additional_client().await?;
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let server = tokio::spawn(serve_with_store(
        listener,
        async move {
            drop(shutdown_rx.await);
        },
        ServerDependencies::new(
            Telemetry::isolated_for_test(),
            ServerDatabases::new(server_database, publication_database),
            Arc::clone(&authority),
            reader,
            super::unused_control_authenticator()?,
            [7; 32],
        ),
    ));
    assert_unauthenticated_body_does_not_consume_admission(address).await?;

    let repository = tempfile::tempdir()?;
    initialize_repository(repository.path())?;
    let expected = git_output(repository.path(), &["rev-parse", "HEAD"])?;
    let first_push = push(repository.path(), address)?;
    assert!(
        !first_push.status.success(),
        "the injected first publication failure unexpectedly succeeded"
    );
    let pushed = push(repository.path(), address)?;
    assert!(
        pushed.status.success(),
        "retried git push failed: {}",
        String::from_utf8_lossy(&pushed.stderr)
    );
    let snapshot = load_published_ref_snapshot(database.client()?, REPOSITORY_ID)
        .await?
        .ok_or("repository snapshot was absent")?;
    assert_eq!(snapshot.refs().len(), 1);
    assert_eq!(snapshot.refs()[0].object_id().to_string(), expected.trim());
    let clone_parent = tempfile::tempdir()?;
    let clone = clone_parent.path().join("clone");
    clone_repository(address, &clone)?;
    assert_eq!(fs::read(clone.join("README.md"))?, b"pushed to Forge\n");
    assert_eq!(authority.full_read_count(), 2);

    exercise_atomic_updates(
        database.client()?,
        &authority,
        repository.path(),
        &clone,
        address,
        expected.trim(),
    )
    .await?;

    let _shutdown_result = shutdown_tx.send(());
    server.await??;
    database.close().await
}

async fn exercise_atomic_updates(
    client: &tokio_postgres::Client,
    authority: &MemoryStore,
    repository: &std::path::Path,
    clone: &std::path::Path,
    address: std::net::SocketAddr,
    initial_id: &str,
) -> TestResult {
    fs::write(repository.join("README.md"), b"updated in Forge\n")?;
    let mut updated_payload = vec![b'a'; 256 * 1024];
    updated_payload[128 * 1024] = b'b';
    fs::write(repository.join("payload.bin"), &updated_payload)?;
    run_git(repository, &["add", "README.md", "payload.bin"])?;
    run_git(repository, &["commit", "--quiet", "-m", "update"])?;
    let updated_id = git_output(repository, &["rev-parse", "HEAD"])?;
    let updated = push_atomic(repository, address, initial_id)?;
    assert!(
        updated.status.success(),
        "incremental git push failed: {}",
        String::from_utf8_lossy(&updated.stderr)
    );
    assert_eq!(authority.full_read_count(), 4);
    assert_atomic_snapshot(client, updated_id.trim(), initial_id).await?;
    assert_update_receipt(client, updated_id.trim(), initial_id).await?;
    let ref_only = push_existing_refs(repository, address, initial_id, updated_id.trim())?;
    assert!(
        ref_only.status.success(),
        "ref-only atomic git push failed: {}",
        String::from_utf8_lossy(&ref_only.stderr)
    );
    assert_eq!(authority.full_read_count(), 4);
    assert_ref_only_snapshot(client, updated_id.trim(), initial_id).await?;
    assert_stale_atomic_push_is_reported(repository, address, initial_id, updated_id.trim())
        .await?;
    assert_ref_only_snapshot(client, updated_id.trim(), initial_id).await?;
    assert_successful_push_returns_receipt(repository, client, address, updated_id.trim()).await?;
    fetch_repository(clone)?;
    assert_eq!(
        git_output(clone, &["show", "origin/main:README.md"])?,
        "updated in Forge\n"
    );
    assert_eq!(
        git_bytes(clone, &["show", "origin/main:payload.bin"])?,
        updated_payload
    );
    assert_ref_deletion_and_protected_rejection(client, authority, repository, address).await?;
    Ok(())
}

async fn assert_ref_deletion_and_protected_rejection(
    client: &tokio_postgres::Client,
    authority: &MemoryStore,
    repository: &std::path::Path,
    address: std::net::SocketAddr,
) -> TestResult {
    let object_reads = authority.full_read_count();
    let object_count = client
        .query_one(
            "SELECT COUNT(*) FROM object_locations WHERE repository_id = $1",
            &[&REPOSITORY_ID],
        )
        .await?
        .try_get::<_, i64>(0)?;
    assert_atomic_protected_deletion_is_rejected(client, repository, address).await?;

    let deleted = delete_refs(repository, address, &["archive"])?;
    assert!(
        deleted.status.success(),
        "git ref deletion failed: {}",
        String::from_utf8_lossy(&deleted.stderr)
    );
    let archive_count = client
        .query_one(
            "SELECT COUNT(*) FROM repository_refs \
             WHERE repository_id = $1 AND name = 'refs/heads/archive'",
            &[&REPOSITORY_ID],
        )
        .await?
        .try_get::<_, i64>(0)?;
    assert_eq!(archive_count, 0);
    let retained_count = client
        .query_one(
            "SELECT COUNT(*) FROM object_locations WHERE repository_id = $1",
            &[&REPOSITORY_ID],
        )
        .await?
        .try_get::<_, i64>(0)?;
    assert_eq!(retained_count, object_count);
    assert_eq!(authority.full_read_count(), object_reads);
    let deletion = client
        .query_one(
            "SELECT receipt.publication_attempt_id, result.previous_object_id, \
                    result.new_object_id \
             FROM publication_receipts AS receipt \
             JOIN publication_receipt_refs AS result \
               ON result.repository_id = receipt.repository_id \
              AND result.publication_attempt_id = receipt.publication_attempt_id \
             WHERE receipt.repository_id = $1 AND receipt.generation = 5",
            &[&REPOSITORY_ID],
        )
        .await?;
    let receipt_id = deletion.try_get::<_, Uuid>(0)?;
    assert!(deletion.try_get::<_, Option<&[u8]>>(1)?.is_some());
    assert_eq!(deletion.try_get::<_, Option<&[u8]>>(2)?, None);
    let receipt = find_publication_receipt(client, REPOSITORY_ID, receipt_id)
        .await?
        .ok_or("deletion receipt was absent")?;
    assert_eq!(receipt.refs().len(), 1);
    assert_eq!(receipt.refs()[0].new_object_id(), None);
    Ok(())
}

async fn assert_atomic_protected_deletion_is_rejected(
    client: &tokio_postgres::Client,
    repository: &std::path::Path,
    address: std::net::SocketAddr,
) -> TestResult {
    client
        .execute(
            "INSERT INTO protected_refs (repository_id, ref_name, required_approvals) \
             VALUES ($1, 'refs/heads/main', 1)",
            &[&REPOSITORY_ID],
        )
        .await?;
    let rejected = delete_refs(repository, address, &["main", "archive"])?;
    assert!(!rejected.status.success());
    assert!(
        String::from_utf8_lossy(&rejected.stderr)
            .contains("protected ref requires a reviewed change")
    );
    let preserved_count = client
        .query_one(
            "SELECT COUNT(*) FROM repository_refs \
             WHERE repository_id = $1 \
               AND name = ANY(ARRAY['refs/heads/main', 'refs/heads/archive'])",
            &[&REPOSITORY_ID],
        )
        .await?
        .try_get::<_, i64>(0)?;
    assert_eq!(preserved_count, 2);
    let main_count = client
        .query_one(
            "SELECT COUNT(*) FROM repository_refs \
             WHERE repository_id = $1 AND name = 'refs/heads/main'",
            &[&REPOSITORY_ID],
        )
        .await?
        .try_get::<_, i64>(0)?;
    assert_eq!(main_count, 1);
    Ok(())
}

async fn assert_update_receipt(
    client: &tokio_postgres::Client,
    current: &str,
    initial: &str,
) -> TestResult {
    let row = client
        .query_one(
            "SELECT publication_attempt_id FROM publication_receipts \
             WHERE repository_id = $1 AND generation = 2",
            &[&REPOSITORY_ID],
        )
        .await?;
    let receipt_id = row.try_get::<_, Uuid>(0)?;
    let refs = receipt_ref_rows(client, receipt_id).await?;
    assert_eq!(refs.len(), 2);
    assert_eq!(refs[0].try_get::<_, &str>(0)?, "refs/heads/main");
    assert_eq!(
        refs[0]
            .try_get::<_, Option<&[u8]>>(1)?
            .ok_or("main update omitted its previous object")?
            .to_vec(),
        hex_object_id(initial)?
    );
    assert_eq!(refs[0].try_get::<_, &[u8]>(2)?, hex_object_id(current)?);
    assert_eq!(refs[1].try_get::<_, &str>(0)?, "refs/heads/mirror");
    assert_eq!(refs[1].try_get::<_, Option<&[u8]>>(1)?, None);
    assert_eq!(refs[1].try_get::<_, &[u8]>(2)?, hex_object_id(initial)?);
    Ok(())
}

async fn assert_successful_push_returns_receipt(
    repository: &std::path::Path,
    client: &tokio_postgres::Client,
    address: std::net::SocketAddr,
    target: &str,
) -> TestResult {
    let mut body = Vec::new();
    append_packet_line(
        &mut body,
        &format!(
            "0000000000000000000000000000000000000000 {target} refs/heads/receipt\0\
             report-status atomic object-format=sha1"
        ),
    );
    body.extend_from_slice(b"0000");
    body.extend(git_empty_pack(repository)?);
    let client_http: Client<_, Full<Bytes>> = Client::builder(TokioExecutor::new()).build_http();
    let response = client_http
        .request(
            Request::post(format!(
                "http://{address}/test-owner/repository-{REPOSITORY_ID}/git-receive-pack"
            ))
            .header(
                header::CONTENT_TYPE,
                "application/x-git-receive-pack-request",
            )
            .header(
                header::AUTHORIZATION,
                "Basic Zm9yZ2U6Zm9yZ2UtcHVzaC10b2tlbg==",
            )
            .body(Full::new(Bytes::from(body)))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let receipt_id = response
        .headers()
        .get("x-forge-publication-receipt")
        .ok_or("successful push omitted its receipt header")?
        .to_str()?
        .parse::<Uuid>()?;
    let body = response.into_body().collect().await?.to_bytes();
    assert!(body.windows(3).any(|window| window == b"ok "));
    let receipt = client
        .query_one(
            "SELECT generation, actor_id FROM publication_receipts \
             WHERE repository_id = $1 AND publication_attempt_id = $2",
            &[&REPOSITORY_ID, &receipt_id],
        )
        .await?;
    assert_eq!(receipt.try_get::<_, i64>(0)?, 4);
    assert_eq!(receipt.try_get::<_, Uuid>(1)?, ACTOR_ID);
    let refs = receipt_ref_rows(client, receipt_id).await?;
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].try_get::<_, &str>(0)?, "refs/heads/receipt");
    assert_eq!(refs[0].try_get::<_, Option<&[u8]>>(1)?, None);
    assert_eq!(refs[0].try_get::<_, &[u8]>(2)?, hex_object_id(target)?);
    let receipt_count = client
        .query_one(
            "SELECT COUNT(*) FROM publication_receipts WHERE repository_id = $1",
            &[&REPOSITORY_ID],
        )
        .await?
        .try_get::<_, i64>(0)?;
    assert_eq!(receipt_count, 4);
    Ok(())
}

async fn receipt_ref_rows(
    client: &tokio_postgres::Client,
    receipt_id: Uuid,
) -> Result<Vec<tokio_postgres::Row>, tokio_postgres::Error> {
    client
        .query(
            "SELECT name, previous_object_id, new_object_id \
             FROM publication_receipt_refs \
             WHERE repository_id = $1 AND publication_attempt_id = $2 ORDER BY name",
            &[&REPOSITORY_ID, &receipt_id],
        )
        .await
}

fn hex_object_id(value: &str) -> TestResult<Vec<u8>> {
    Ok(value
        .parse::<forge_core::GitObjectId>()?
        .as_bytes()
        .to_vec())
}

async fn assert_atomic_snapshot(
    client: &tokio_postgres::Client,
    main: &str,
    mirror: &str,
) -> TestResult {
    let snapshot = load_published_ref_snapshot(client, REPOSITORY_ID)
        .await?
        .ok_or("atomic-push snapshot was absent")?;
    assert_eq!(snapshot.refs().len(), 2);
    assert_ref(&snapshot, "refs/heads/main", main, 2)?;
    assert_ref(&snapshot, "refs/heads/mirror", mirror, 2)
}

async fn assert_ref_only_snapshot(
    client: &tokio_postgres::Client,
    current: &str,
    initial: &str,
) -> TestResult {
    let snapshot = load_published_ref_snapshot(client, REPOSITORY_ID)
        .await?
        .ok_or("ref-only atomic-push snapshot was absent")?;
    assert_eq!(snapshot.refs().len(), 4);
    assert_ref(&snapshot, "refs/heads/main", current, 2)?;
    assert_ref(&snapshot, "refs/heads/mirror", initial, 2)?;
    assert_ref(&snapshot, "refs/heads/archive", initial, 3)?;
    assert_ref(&snapshot, "refs/heads/release", current, 3)
}

fn assert_ref(
    snapshot: &forge_postgres::PublishedRefSnapshot,
    name: &str,
    object_id: &str,
    generation: i64,
) -> TestResult {
    let published = snapshot
        .refs()
        .iter()
        .find(|published| published.name().as_str() == name)
        .ok_or_else(|| format!("missing {name}"))?;
    assert_eq!(published.object_id().to_string(), object_id);
    assert_eq!(published.generation(), generation);
    Ok(())
}

async fn assert_stale_atomic_push_is_reported(
    repository: &std::path::Path,
    address: std::net::SocketAddr,
    initial: &str,
    current: &str,
) -> TestResult {
    let mut body = Vec::new();
    append_packet_line(
        &mut body,
        &format!("{initial} {initial} refs/heads/main\0report-status atomic object-format=sha1"),
    );
    append_packet_line(&mut body, &format!("{current} {current} refs/heads/mirror"));
    body.extend_from_slice(b"0000");
    body.extend(git_empty_pack(repository)?);
    let client: Client<_, Full<Bytes>> = Client::builder(TokioExecutor::new()).build_http();
    let response = client
        .request(
            Request::post(format!(
                "http://{address}/test-owner/repository-{REPOSITORY_ID}/git-receive-pack"
            ))
            .header(
                header::CONTENT_TYPE,
                "application/x-git-receive-pack-request",
            )
            .header(
                header::AUTHORIZATION,
                "Basic Zm9yZ2U6Zm9yZ2UtcHVzaC10b2tlbg==",
            )
            .body(Full::new(Bytes::from(body)))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .headers()
            .get("x-forge-publication-receipt")
            .is_none()
    );
    let response = response.into_body().collect().await?.to_bytes();
    assert_eq!(
        response
            .windows(3)
            .filter(|window| *window == b"ng ")
            .count(),
        2
    );
    assert!(
        response
            .windows(15)
            .any(|window| window == b"refs/heads/main")
    );
    assert!(
        response
            .windows(17)
            .any(|window| window == b"refs/heads/mirror")
    );
    Ok(())
}

fn append_packet_line(body: &mut Vec<u8>, line: &str) {
    body.extend(format!("{:04x}", line.len() + 4).as_bytes());
    body.extend(line.as_bytes());
}

fn git_empty_pack(repository: &std::path::Path) -> TestResult<Vec<u8>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(["pack-objects", "--stdout"])
        .stdin(Stdio::null())
        .output()?;
    assert!(output.status.success());
    Ok(output.stdout)
}

async fn assert_unauthenticated_body_does_not_consume_admission(
    address: std::net::SocketAddr,
) -> TestResult {
    let mut stalled = Vec::new();
    for _ in 0..super::MAX_CONCURRENT_PUSHES {
        let mut connection = TcpStream::connect(address).await?;
        connection
            .write_all(
                format!(
                    "POST /test-owner/repository-{REPOSITORY_ID}/git-receive-pack HTTP/1.1\r\n\
                     Host: {address}\r\n\
                     Content-Type: application/x-git-receive-pack-request\r\n\
                     Content-Length: 1024\r\n\r\n"
                )
                .as_bytes(),
            )
            .await?;
        stalled.push(connection);
    }

    let client: Client<_, Empty<Bytes>> = Client::builder(TokioExecutor::new()).build_http();
    for _ in 0..100 {
        let response = push_probe(&client, address).await?;
        assert_eq!(response, StatusCode::UNAUTHORIZED);
        tokio::task::yield_now().await;
    }
    drop(stalled);
    Ok(())
}

async fn push_probe(
    client: &Client<hyper_util::client::legacy::connect::HttpConnector, Empty<Bytes>>,
    address: std::net::SocketAddr,
) -> TestResult<StatusCode> {
    let request = Request::post(format!(
        "http://{address}/test-owner/repository-{REPOSITORY_ID}/git-receive-pack"
    ))
    .header(
        header::CONTENT_TYPE,
        "application/x-git-receive-pack-request",
    )
    .body(Empty::new())?;
    Ok(client.request(request).await?.status())
}

fn push(
    repository: &std::path::Path,
    address: std::net::SocketAddr,
) -> TestResult<std::process::Output> {
    Ok(Command::new("git")
        .env("GIT_TERMINAL_PROMPT", "0")
        .arg("-C")
        .arg(repository)
        .args([
            "-c",
            "protocol.version=0",
            "-c",
            "http.extraHeader=Authorization: Basic Zm9yZ2U6Zm9yZ2UtcHVzaC10b2tlbg==",
            "-c",
            "http.postBuffer=1048576",
            "push",
            "--quiet",
            &format!("http://{address}/test-owner/repository-{REPOSITORY_ID}"),
            "HEAD:refs/heads/main",
        ])
        .output()?)
}

fn push_atomic(
    repository: &std::path::Path,
    address: std::net::SocketAddr,
    mirror_target: &str,
) -> TestResult<std::process::Output> {
    Ok(authenticated_push(repository)
        .args([
            "push",
            "--atomic",
            "--quiet",
            &format!("http://{address}/test-owner/repository-{REPOSITORY_ID}"),
            "HEAD:refs/heads/main",
        ])
        .arg(format!("{mirror_target}:refs/heads/mirror"))
        .output()?)
}

fn push_existing_refs(
    repository: &std::path::Path,
    address: std::net::SocketAddr,
    initial: &str,
    current: &str,
) -> TestResult<std::process::Output> {
    Ok(authenticated_push(repository)
        .args(["push", "--atomic", "--quiet"])
        .arg(format!(
            "http://{address}/test-owner/repository-{REPOSITORY_ID}"
        ))
        .arg(format!("{initial}:refs/heads/archive"))
        .arg(format!("{current}:refs/heads/release"))
        .output()?)
}

fn delete_refs(
    repository: &std::path::Path,
    address: std::net::SocketAddr,
    names: &[&str],
) -> TestResult<std::process::Output> {
    let mut command = authenticated_push(repository);
    command.args(["push", "--atomic", "--quiet"]).arg(format!(
        "http://{address}/test-owner/repository-{REPOSITORY_ID}"
    ));
    for name in names {
        command.arg(format!(":refs/heads/{name}"));
    }
    Ok(command.output()?)
}

fn authenticated_push(repository: &std::path::Path) -> Command {
    let mut command = Command::new("git");
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .arg("-C")
        .arg(repository)
        .args([
            "-c",
            "protocol.version=0",
            "-c",
            "http.extraHeader=Authorization: Basic Zm9yZ2U6Zm9yZ2UtcHVzaC10b2tlbg==",
        ]);
    command
}

fn clone_repository(address: std::net::SocketAddr, destination: &std::path::Path) -> TestResult {
    let output = Command::new("git")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "-c",
            "protocol.version=0",
            "-c",
            "http.extraHeader=Authorization: Basic Zm9yZ2U6Zm9yZ2UtcHVzaC10b2tlbg==",
            "clone",
            "--quiet",
            &format!("http://{address}/test-owner/repository-{REPOSITORY_ID}"),
        ])
        .arg(destination)
        .output()?;
    assert!(
        output.status.success(),
        "git clone failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn fetch_repository(repository: &std::path::Path) -> TestResult {
    run_git(
        repository,
        &[
            "-c",
            "http.extraHeader=Authorization: Basic Zm9yZ2U6Zm9yZ2UtcHVzaC10b2tlbg==",
            "fetch",
            "--quiet",
            "origin",
        ],
    )
}

fn initialize_repository(path: &std::path::Path) -> TestResult {
    run_git(path, &["init", "--quiet"])?;
    run_git(path, &["config", "user.name", "Forge Push Test"])?;
    run_git(path, &["config", "user.email", "forge@example.invalid"])?;
    fs::write(path.join("README.md"), b"pushed to Forge\n")?;
    fs::write(path.join("payload.bin"), vec![b'a'; 256 * 1024])?;
    fs::write(
        path.join("large.bin"),
        deterministic_payload(2 * 1_024 * 1_024),
    )?;
    run_git(path, &["add", "README.md", "payload.bin", "large.bin"])?;
    run_git(path, &["commit", "--quiet", "-m", "initial"])
}

fn deterministic_payload(length: usize) -> Vec<u8> {
    let mut payload = Vec::with_capacity(length);
    let mut counter = 0_u64;
    while payload.len() < length {
        payload.extend_from_slice(&Sha256::digest(counter.to_le_bytes()));
        counter += 1;
    }
    payload.truncate(length);
    payload
}

fn run_git(path: &std::path::Path, arguments: &[&str]) -> TestResult {
    let output = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(arguments)
        .output()?;
    assert!(
        output.status.success(),
        "git {} failed: {}",
        arguments.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn git_output(path: &std::path::Path, arguments: &[&str]) -> TestResult<String> {
    Ok(String::from_utf8(git_bytes(path, arguments)?)?)
}

fn git_bytes(path: &std::path::Path, arguments: &[&str]) -> TestResult<Vec<u8>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(arguments)
        .output()?;
    assert!(output.status.success());
    Ok(output.stdout)
}

async fn seed_repository_and_access(client: &tokio_postgres::Client) -> TestResult {
    let credential_id = Uuid::from_u128(0x5000_0000_0000_0000_0000_0000_0000_0131);
    let digest: [u8; 32] = Sha256::digest(b"forge-push-token").into();
    crate::test_support::insert_test_repository(client, REPOSITORY_ID).await?;
    client
        .execute(
            "INSERT INTO actors (id, kind, handle) VALUES ($1, 'service', 'push-test')",
            &[&ACTOR_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO credentials \
             (id, actor_id, repository_id, token_digest, expires_at) \
             VALUES ($1, $2, $3, $4, CURRENT_TIMESTAMP + INTERVAL '5 minutes')",
            &[
                &credential_id,
                &ACTOR_ID,
                &REPOSITORY_ID,
                &digest.as_slice(),
            ],
        )
        .await?;
    client
        .execute(
            "INSERT INTO repository_permissions (repository_id, actor_id, permission) \
             VALUES ($1, $2, 'write')",
            &[&REPOSITORY_ID, &ACTOR_ID],
        )
        .await?;
    Ok(())
}
