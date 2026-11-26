use std::{error::Error, net::SocketAddr};

use http_body_util::{BodyExt, Full};
use hyper::{Request, StatusCode, body::Bytes};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use prost::Message;

pub(crate) async fn grpc_web_unary<M: Message + Default>(
    address: SocketAddr,
    service: &str,
    method: &str,
    token: &str,
    message: Vec<u8>,
) -> Result<M, Box<dyn Error + Send + Sync>> {
    let mut frame = Vec::with_capacity(message.len() + 5);
    frame.push(0);
    frame.extend_from_slice(&u32::try_from(message.len())?.to_be_bytes());
    frame.extend_from_slice(&message);
    let request = Request::post(format!("http://{address}/{service}/{method}"))
        .header("content-type", "application/grpc-web+proto")
        .header("x-grpc-web", "1")
        .header("authorization", format!("Bearer {token}"))
        .body(Full::new(Bytes::from(frame)))?;
    let client: Client<_, Full<Bytes>> = Client::builder(TokioExecutor::new()).build_http();
    let response = client.request(request).await?;
    if response.status() != StatusCode::OK {
        return Err(format!("gRPC-Web returned HTTP {}", response.status()).into());
    }
    if response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        != Some("application/grpc-web+proto")
    {
        return Err("response was not encoded as gRPC-Web".into());
    }
    if let Some(status) = response
        .headers()
        .get("grpc-status")
        .and_then(|value| value.to_str().ok())
        .filter(|status| *status != "0")
    {
        return Err(format!("grpc-status: {status}").into());
    }
    let body = response.into_body().collect().await?.to_bytes();
    if body.len() < 5 {
        return Err("gRPC-Web response omitted its message frame".into());
    }
    if body[0] & 0x80 != 0 {
        return Err(String::from_utf8_lossy(&body[5..]).into_owned().into());
    }
    let length = u32::from_be_bytes(body[1..5].try_into()?) as usize;
    let end = 5_usize
        .checked_add(length)
        .ok_or("gRPC-Web response length overflowed")?;
    let message = body.get(5..end).ok_or("gRPC-Web response was truncated")?;
    Ok(M::decode(message)?)
}
