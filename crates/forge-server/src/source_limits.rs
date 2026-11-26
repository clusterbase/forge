use std::{future::Future, time::Duration};

use tonic::{Request, Status};

pub(super) const MAX_SOURCE_OPERATION_DURATION: Duration = Duration::from_secs(10);

pub(super) fn operation_timeout<T>(request: &Request<T>) -> Duration {
    client_timeout(request).map_or(MAX_SOURCE_OPERATION_DURATION, |client_timeout| {
        client_timeout.min(MAX_SOURCE_OPERATION_DURATION)
    })
}

pub(super) fn client_timeout<T>(request: &Request<T>) -> Option<Duration> {
    request
        .metadata()
        .get("grpc-timeout")
        .and_then(|value| value.to_str().ok())
        .and_then(parse_grpc_timeout)
}

fn parse_grpc_timeout(value: &str) -> Option<Duration> {
    let unit_index = value.len().checked_sub(1)?;
    let (digits, unit) = value.split_at(unit_index);
    if digits.is_empty() || digits.len() > 8 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let amount = digits.parse::<u64>().ok()?;
    match unit {
        "H" => amount.checked_mul(60 * 60).map(Duration::from_secs),
        "M" => amount.checked_mul(60).map(Duration::from_secs),
        "S" => Some(Duration::from_secs(amount)),
        "m" => Some(Duration::from_millis(amount)),
        "u" => Some(Duration::from_micros(amount)),
        "n" => Some(Duration::from_nanos(amount)),
        _ => None,
    }
}

pub(super) async fn within_deadline<T>(
    duration: Duration,
    operation: impl Future<Output = Result<T, Status>>,
) -> Result<T, Status> {
    tokio::time::timeout(duration, operation)
        .await
        .map_err(|_| Status::deadline_exceeded("source query timed out"))?
}

pub(super) async fn within_deadline_at<T>(
    deadline: tokio::time::Instant,
    operation: impl Future<Output = Result<T, Status>>,
) -> Result<T, Status> {
    tokio::time::timeout_at(deadline, operation)
        .await
        .map_err(|_| Status::deadline_exceeded("source query timed out"))?
}

#[cfg(test)]
mod tests {
    use tonic::metadata::MetadataValue;

    use super::*;

    #[test]
    fn client_deadline_is_capped_by_the_server_limit() {
        let mut request = Request::new(());
        request.set_timeout(Duration::from_millis(25));
        assert_eq!(operation_timeout(&request), Duration::from_millis(25));

        request.set_timeout(MAX_SOURCE_OPERATION_DURATION * 2);
        assert_eq!(operation_timeout(&request), MAX_SOURCE_OPERATION_DURATION);

        request
            .metadata_mut()
            .insert("grpc-timeout", MetadataValue::from_static("invalid"));
        assert_eq!(operation_timeout(&request), MAX_SOURCE_OPERATION_DURATION);
    }
}
