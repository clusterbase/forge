use std::{convert::Infallible, future::Future, sync::Arc, time::Duration};

use axum::{body::Body, http::Request};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures_util::{future::poll_fn, poll};
use tokio::sync::{Semaphore, mpsc, oneshot};

use super::{Bytes, TestDatabase, TestResult, migrate, seed_repository_and_access};
use crate::{AppState, ObjectReader, ServerDatabases, Telemetry, receive_push_body};

#[test]
fn progressing_push_body_can_take_longer_than_a_minute() -> TestResult {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(body_contract())
}

async fn body_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository_and_access(database.client()?).await?;
    let cache = tempfile::tempdir()?;
    let state = AppState {
        telemetry: Telemetry::isolated_for_test(),
        databases: ServerDatabases::new(
            Arc::new(database.additional_client().await?),
            database.additional_client().await?,
        ),
        authority: Arc::new(crate::test_store::MemoryStore::default()),
        object_reader: Arc::new(ObjectReader::new(cache.path(), 1_024, 4_096)?),
        control_authenticator: crate::unused_control_authenticator()?,
        fetch_slots: Arc::new(Semaphore::new(2)),
        push_slots: Arc::new(Semaphore::new(2)),
        import_slots: Arc::new(Semaphore::new(2)),
        web_app: None,
    };
    let (sender, mut receiver) = mpsc::unbounded_channel::<Result<Bytes, Infallible>>();
    let (started_tx, started_rx) = oneshot::channel();
    let mut started_tx = Some(started_tx);
    let stream = futures_util::stream::poll_fn(move |cx| {
        if let Some(started) = started_tx.take() {
            let _sent = started.send(());
        }
        receiver.poll_recv(cx)
    });
    let request = Request::post("/")
        .header("content-type", "application/x-git-receive-pack-request")
        .header(
            "authorization",
            format!("Basic {}", STANDARD.encode("forge:forge-push-token")),
        )
        .body(Body::from_stream(stream))?;
    let owner = "test-owner";
    let name = format!("repository-{}", super::REPOSITORY_ID);
    let mut reading = Box::pin(receive_push_body(&state, owner, &name, request));
    tokio::select! {
        started = started_rx => started?,
        _result = &mut reading => return Err("push rejected before reading body".into()),
    }
    tokio::time::pause();
    for _ in 0..3 {
        tokio::time::advance(Duration::from_secs(25)).await;
        sender.send(Ok(Bytes::from_static(b"part")))?;
        assert!(
            poll!(&mut reading).is_pending(),
            "progressing upload timed out"
        );
    }
    drop(sender);
    let result = poll_fn(|cx| reading.as_mut().poll(cx)).await;
    tokio::time::resume();
    let (_repository, _actor, admission, body) =
        result.map_err(|r| format!("push rejected: {}", r.status()))?;
    assert_eq!(body, "partpartpart");
    drop(admission);
    assert_eq!(state.push_slots.available_permits(), 2);
    drop(reading);
    drop(state);
    database.close().await
}
