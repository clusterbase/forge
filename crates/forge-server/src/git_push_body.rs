//! Bounded receive-pack body reads after authentication and admission.

use std::time::Duration;

use axum::{
    body::{Body, Bytes},
    http::StatusCode,
};
use forge_git::MAX_RECEIVE_PACK_REQUEST_BYTES;
use futures_util::TryStreamExt as _;
use tokio::time::{Instant, timeout_at};

// Match the production ingress ceiling without letting idle peers occupy a
// push slot for that entire duration. Empty frames are not upload progress.
const MAX_DURATION: Duration = Duration::from_mins(30);
const MAX_IDLE: Duration = Duration::from_mins(1);

#[cfg(test)]
mod tests;

pub(super) async fn read(body: Body) -> Result<Bytes, StatusCode> {
    let mut stream = body.into_data_stream();
    let started = Instant::now();
    let deadline = started + MAX_DURATION;
    let mut idle_deadline = started + MAX_IDLE;
    let mut bytes = Vec::new();
    loop {
        let next_deadline = deadline.min(idle_deadline);
        if Instant::now() >= next_deadline {
            return Err(StatusCode::REQUEST_TIMEOUT);
        }
        let chunk = timeout_at(next_deadline, stream.try_next())
            .await
            .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
            .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
        // Tokio may return an already-ready chunk before polling its timer.
        if Instant::now() >= next_deadline {
            return Err(StatusCode::REQUEST_TIMEOUT);
        }
        let Some(chunk) = chunk else {
            return Ok(Bytes::from(bytes));
        };
        if chunk.len() > MAX_RECEIVE_PACK_REQUEST_BYTES - bytes.len() {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        if !chunk.is_empty() {
            bytes.extend_from_slice(&chunk);
            idle_deadline = Instant::now() + MAX_IDLE;
        }
    }
}
