use http_body_util::{BodyExt as _, Full};
use hyper::{Request, StatusCode, body::Bytes};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};

use super::TestResult;

pub(super) async fn grpc_web_call(
    address: std::net::SocketAddr,
    token: &str,
    method: &str,
    message: Vec<u8>,
    timeout: Option<&str>,
) -> TestResult<(hyper::HeaderMap, Bytes)> {
    let mut frame = Vec::with_capacity(message.len() + 5);
    frame.push(0);
    frame.extend_from_slice(&u32::try_from(message.len())?.to_be_bytes());
    frame.extend_from_slice(&message);
    let mut request = Request::post(format!("http://{address}/forge.v1.SourceService/{method}"))
        .header("content-type", "application/grpc-web+proto")
        .header("x-grpc-web", "1")
        .header("authorization", format!("Bearer {token}"));
    if let Some(timeout) = timeout {
        request = request.header("grpc-timeout", timeout);
    }
    let request = request.body(Full::new(Bytes::from(frame)))?;
    let client: Client<_, Full<Bytes>> = Client::builder(TokioExecutor::new()).build_http();
    let response = client.request(request).await?;
    if response.status() != StatusCode::OK {
        return Err(format!("gRPC-Web returned HTTP {}", response.status()).into());
    }
    let headers = response.headers().clone();
    let body = response.into_body().collect().await?.to_bytes();
    Ok((headers, body))
}
