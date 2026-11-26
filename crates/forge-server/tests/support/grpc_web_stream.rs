use std::{error::Error, net::SocketAddr, time::Duration};

use http_body_util::{BodyExt, Full};
use hyper::{Request, StatusCode, body::Bytes, body::Incoming};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use prost::Message;

pub(crate) async fn grpc_web_server_stream<M: Message + Default>(
    address: SocketAddr,
    service: &str,
    method: &str,
    token: &str,
    message: Vec<u8>,
    message_count: usize,
) -> Result<Vec<M>, Box<dyn Error + Send + Sync>> {
    let (initial_status, mut body) =
        response_body(address, service, method, token, message).await?;
    if let Some(status) = initial_status {
        return Err(format!("gRPC-Web stream returned grpc-status {status}").into());
    }
    tokio::time::timeout(Duration::from_secs(5), async move {
        let mut buffer = Vec::new();
        let mut messages = Vec::with_capacity(message_count);
        while messages.len() < message_count {
            let frame = body
                .frame()
                .await
                .ok_or("gRPC-Web stream ended before all messages")??;
            if let Ok(data) = frame.into_data() {
                buffer.extend_from_slice(&data);
            }
            decode_stream_frames(&mut buffer, &mut messages)?;
        }
        Ok::<_, Box<dyn Error + Send + Sync>>(messages)
    })
    .await?
}

pub(crate) async fn grpc_web_server_stream_status(
    address: SocketAddr,
    service: &str,
    method: &str,
    token: &str,
    message: Vec<u8>,
) -> Result<u16, Box<dyn Error + Send + Sync>> {
    let (initial_status, mut body) =
        response_body(address, service, method, token, message).await?;
    if let Some(status) = initial_status {
        return Ok(status);
    }
    tokio::time::timeout(Duration::from_secs(5), async move {
        let mut buffer = Vec::new();
        loop {
            let frame = body
                .frame()
                .await
                .ok_or("gRPC-Web stream ended without trailers")??;
            match frame.into_data() {
                Ok(data) => buffer.extend_from_slice(&data),
                Err(frame) => {
                    if let Ok(trailers) = frame.into_trailers() {
                        return grpc_status(&trailers);
                    }
                }
            }
            if let Some(status) = decode_stream_status(&mut buffer)? {
                return Ok(status);
            }
        }
    })
    .await?
}

async fn response_body(
    address: SocketAddr,
    service: &str,
    method: &str,
    token: &str,
    message: Vec<u8>,
) -> Result<(Option<u16>, Incoming), Box<dyn Error + Send + Sync>> {
    let mut request_frame = Vec::with_capacity(message.len() + 5);
    request_frame.push(0);
    request_frame.extend_from_slice(&u32::try_from(message.len())?.to_be_bytes());
    request_frame.extend_from_slice(&message);
    let request = Request::post(format!("http://{address}/{service}/{method}"))
        .header("content-type", "application/grpc-web+proto")
        .header("x-grpc-web", "1")
        .header("authorization", format!("Bearer {token}"))
        .body(Full::new(Bytes::from(request_frame)))?;
    let client: Client<_, Full<Bytes>> = Client::builder(TokioExecutor::new()).build_http();
    let response = client.request(request).await?;
    if response.status() != StatusCode::OK {
        return Err(format!("gRPC-Web returned HTTP {}", response.status()).into());
    }
    let status = response.headers().get("grpc-status").map(|value| {
        value
            .to_str()
            .map_err(Box::<dyn Error + Send + Sync>::from)?
            .parse()
            .map_err(Box::<dyn Error + Send + Sync>::from)
    });
    Ok((status.transpose()?, response.into_body()))
}

fn grpc_status(trailers: &hyper::HeaderMap) -> Result<u16, Box<dyn Error + Send + Sync>> {
    Ok(trailers
        .get("grpc-status")
        .ok_or("gRPC-Web trailers omitted grpc-status")?
        .to_str()?
        .parse()?)
}

fn decode_stream_frames<M: Message + Default>(
    buffer: &mut Vec<u8>,
    messages: &mut Vec<M>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    loop {
        let Some(header) = buffer.get(..5) else {
            return Ok(());
        };
        let length = u32::from_be_bytes(header[1..5].try_into()?) as usize;
        let end = 5_usize
            .checked_add(length)
            .ok_or("gRPC-Web stream frame length overflowed")?;
        let Some(frame) = buffer.get(..end) else {
            return Ok(());
        };
        if header[0] & 0x80 != 0 {
            return Err(String::from_utf8_lossy(&frame[5..]).into_owned().into());
        }
        messages.push(M::decode(&frame[5..])?);
        buffer.drain(..end);
    }
}

fn decode_stream_status(buffer: &mut Vec<u8>) -> Result<Option<u16>, Box<dyn Error + Send + Sync>> {
    loop {
        let Some(header) = buffer.get(..5) else {
            return Ok(None);
        };
        let length = u32::from_be_bytes(header[1..5].try_into()?) as usize;
        let end = 5_usize
            .checked_add(length)
            .ok_or("gRPC-Web stream frame length overflowed")?;
        let Some(frame) = buffer.get(..end) else {
            return Ok(None);
        };
        if header[0] & 0x80 != 0 {
            let trailers = std::str::from_utf8(&frame[5..])?;
            let status = trailers
                .lines()
                .find_map(|line| line.strip_prefix("grpc-status: "))
                .ok_or("gRPC-Web trailers omitted grpc-status")?
                .parse()?;
            return Ok(Some(status));
        }
        buffer.drain(..end);
    }
}
