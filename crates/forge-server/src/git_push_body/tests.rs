use std::{convert::Infallible, time::Duration};

use axum::{
    body::{Body, Bytes},
    http::StatusCode,
};
use futures_util::{poll, stream};

use super::read;

#[test]
fn stalled_upload_expires_after_one_minute() -> std::io::Result<()> {
    run_test(async {
        let body = Body::from_stream(stream::pending::<Result<Bytes, Infallible>>());
        let start = tokio::time::Instant::now();
        assert_eq!(read(body).await, Err(StatusCode::REQUEST_TIMEOUT));
        assert_eq!(start.elapsed(), Duration::from_mins(1));
    })
}

#[test]
fn empty_chunks_do_not_extend_the_idle_deadline() -> std::io::Result<()> {
    run_test(async {
        let body = Body::from_stream(stream::unfold((), |()| async {
            tokio::time::sleep(Duration::from_secs(25)).await;
            Some((Ok::<_, Infallible>(Bytes::new()), ()))
        }));
        let start = tokio::time::Instant::now();
        assert_eq!(read(body).await, Err(StatusCode::REQUEST_TIMEOUT));
        assert_eq!(start.elapsed(), Duration::from_mins(1));
    })
}

#[test]
fn continuous_progress_cannot_extend_the_total_deadline() -> std::io::Result<()> {
    run_test(async {
        let body = Body::from_stream(stream::unfold((), |()| async {
            tokio::time::sleep(Duration::from_secs(25)).await;
            Some((Ok::<_, Infallible>(Bytes::from_static(b"x")), ()))
        }));
        let start = tokio::time::Instant::now();
        assert_eq!(read(body).await, Err(StatusCode::REQUEST_TIMEOUT));
        assert_eq!(start.elapsed(), Duration::from_mins(30));
    })
}

#[test]
fn queued_bytes_cannot_rescue_an_expired_upload() -> std::io::Result<()> {
    run_test(async {
        let (sender, mut receiver) =
            tokio::sync::mpsc::unbounded_channel::<Result<Bytes, Infallible>>();
        let body = Body::from_stream(stream::poll_fn(move |cx| receiver.poll_recv(cx)));
        let mut reading = std::pin::pin!(read(body));
        assert!(poll!(&mut reading).is_pending());
        tokio::time::advance(Duration::from_secs(61)).await;
        assert!(sender.send(Ok(Bytes::from_static(b"late"))).is_ok());
        drop(sender);
        assert_eq!(reading.await, Err(StatusCode::REQUEST_TIMEOUT));
    })
}

#[test]
fn aggregate_body_size_is_bounded_across_chunks() -> std::io::Result<()> {
    run_test(async {
        let chunk = Bytes::from(vec![0; 1024 * 1024]);
        let body = Body::from_stream(stream::iter(
            (0..66).map(move |_| Ok::<_, Infallible>(chunk.clone())),
        ));
        assert_eq!(read(body).await, Err(StatusCode::PAYLOAD_TOO_LARGE));
    })
}

#[test]
fn broken_body_is_rejected() -> std::io::Result<()> {
    run_test(async {
        let body = Body::from_stream(stream::once(async {
            Err::<Bytes, _>(std::io::Error::other("broken"))
        }));
        assert_eq!(read(body).await, Err(StatusCode::PAYLOAD_TOO_LARGE));
    })
}

fn run_test(test: impl std::future::Future<Output = ()>) -> std::io::Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()?
        .block_on(test);
    Ok(())
}
