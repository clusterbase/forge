use std::{
    error::Error,
    io::{BufRead as _, BufReader},
    process::{Command, Stdio},
    sync::mpsc,
    time::Duration,
};

use forge_protocol::v1::{RepositoryAuditEvent, WatchRepositoryEventsResponse};
use tonic::codegen::tokio_stream::StreamExt as _;

use super::{IDEMPOTENCY_KEY, REPOSITORY_ID, RecordedAuditRequests, RecordedWatchRequests};

pub(super) fn responses(
    requested_cursor: &str,
) -> tonic::codegen::BoxStream<WatchRepositoryEventsResponse> {
    let event = RepositoryAuditEvent {
        sequence: 3,
        repository_id: REPOSITORY_ID.to_owned(),
        actor_id: "40000000-0000-0000-0000-000000000151".to_owned(),
        actor: "alice".to_owned(),
        operation: "issue.comment.create".to_owned(),
        outcome: "accepted".to_owned(),
        target: "#1/comment/2".to_owned(),
        reason: None,
        idempotency_key: Some(IDEMPOTENCY_KEY.to_owned()),
        created_at_unix_seconds: 1_700_000_000,
    };
    let event_cursor = if requested_cursor == "repeated" {
        "cursor-a"
    } else {
        "cursor-b"
    };
    let stream = tonic::codegen::tokio_stream::iter([
        Ok(WatchRepositoryEventsResponse {
            cursor: "cursor-a".to_owned(),
            event: None,
        }),
        Ok(WatchRepositoryEventsResponse {
            cursor: event_cursor.to_owned(),
            event: Some(event),
        }),
    ]);
    if requested_cursor == "keep-open" {
        Box::pin(stream.chain(tonic::codegen::tokio_stream::pending()))
    } else {
        Box::pin(stream)
    }
}

pub(super) async fn prove(
    recorded: &RecordedWatchRequests,
    address: std::net::SocketAddr,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let output = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_forge"))
            .env("FORGE_TOKEN", "cli-test-token")
            .args([
                "audit",
                "watch",
                "--server",
                &format!("http://{address}"),
                "--repo",
                "alice/source-project",
                "--cursor",
                "resume-cursor",
            ])
            .output()
    })
    .await??;
    assert!(!output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout)?,
        "cursor: cursor-a\n\
         - 2023-11-14T22:13:20Z accepted issue.comment.create #1/comment/2 by alice \
         [actor: 40000000-0000-0000-0000-000000000151]\n\
         cursor: cursor-b\n"
    );
    let (authorization, query) = recorded
        .lock()
        .await
        .last()
        .cloned()
        .ok_or("event watch request was not recorded")?;
    assert_eq!(authorization, "Bearer cli-test-token");
    assert_eq!(query.owner, "alice");
    assert_eq!(query.name, "source-project");
    assert_eq!(query.cursor, "resume-cursor");
    assert!(
        String::from_utf8(output.stderr)?
            .contains("Forge event stream ended unexpectedly; resume with --cursor cursor-b")
    );
    prove_live_flush(address)?;
    prove_repeated_cursor_rejected(address).await?;
    Ok(())
}

fn prove_live_flush(address: std::net::SocketAddr) -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_forge"))
        .env("FORGE_TOKEN", "cli-test-token")
        .args([
            "audit",
            "watch",
            "--server",
            &format!("http://{address}"),
            "--repo",
            "alice/source-project",
            "--cursor",
            "keep-open",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let stdout = child.stdout.take().ok_or("watch stdout was not piped")?;
    let (sender, receiver) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().take(3) {
            let _result = sender.send(line);
        }
    });
    let lines = [
        receiver.recv_timeout(Duration::from_secs(2))??,
        receiver.recv_timeout(Duration::from_secs(2))??,
        receiver.recv_timeout(Duration::from_secs(2))??,
    ];
    let remained_open = child.try_wait()?.is_none();
    child.kill()?;
    child.wait()?;
    reader.join().map_err(|_| "stdout reader thread panicked")?;
    assert!(remained_open, "watch exited before its output was observed");
    assert_eq!(lines[0], "cursor: cursor-a");
    assert!(lines[1].contains("accepted issue.comment.create"));
    assert_eq!(lines[2], "cursor: cursor-b");
    Ok(())
}

async fn prove_repeated_cursor_rejected(
    address: std::net::SocketAddr,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let output = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_forge"))
            .env("FORGE_TOKEN", "cli-test-token")
            .args([
                "audit",
                "watch",
                "--server",
                &format!("http://{address}"),
                "--repo",
                "alice/source-project",
                "--cursor",
                "repeated",
            ])
            .output()
    })
    .await??;
    assert!(!output.status.success());
    assert!(String::from_utf8(output.stderr)?.contains("Forge returned a repeated event cursor"));
    Ok(())
}

pub(super) async fn list(
    recorded: &RecordedAuditRequests,
    address: std::net::SocketAddr,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let output = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_forge"))
            .env("FORGE_TOKEN", "cli-test-token")
            .args([
                "audit",
                "list",
                "--server",
                &format!("http://{address}"),
                "--repo",
                "alice/source-project",
                "--limit",
                "2",
                "--page-token",
                "cursor",
            ])
            .output()
    })
    .await??;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout)?,
        "- 2023-11-14T22:13:20Z rejected issue.create #1 by alice (permission_denied) \
         [actor: 40000000-0000-0000-0000-000000000151]\n\
         next-page-token: AAAAAAAAAAE\n"
    );
    let (authorization, query) = recorded
        .lock()
        .await
        .last()
        .cloned()
        .ok_or("audit request was not recorded")?;
    assert_eq!(authorization, "Bearer cli-test-token");
    assert_eq!(query.owner, "alice");
    assert_eq!(query.name, "source-project");
    assert_eq!(query.page_size, 2);
    assert_eq!(query.page_token, "cursor");
    Ok(())
}
