use std::{error::Error, time::Duration};

use forge_protocol::v1::{
    GetBlobRequest, GetBlobResponse, source_service_client::SourceServiceClient,
};
use hyper::body::Bytes;
use prost::Message;
use tonic::{Code, Request, metadata::MetadataValue};

use super::{REPOSITORY_ID, SourceContract, TestResult, expected_blob, grpc_web_call};

pub(super) async fn exercise_blob_api(
    client: &mut SourceServiceClient<tonic::transport::Channel>,
    contract: &SourceContract<'_>,
    reads_before: usize,
) -> TestResult {
    let mut stream = client
        .get_blob(blob_request(
            contract.token,
            contract.commit_id,
            b"README\xff.md",
            1,
        )?)
        .await?
        .into_inner();
    let mut native_chunks = Vec::new();
    while let Some(response) = stream.message().await? {
        native_chunks.push(response.data);
    }
    assert_eq!(native_chunks.len(), 2);
    assert_eq!(native_chunks.concat(), expected_blob());
    assert_eq!(contract.authority.range_read_count(), reads_before + 4);

    let web_chunks = grpc_web_get_blob(
        contract.address,
        contract.token,
        contract.commit_id,
        b"README\xff.md",
        1,
    )
    .await?;
    assert_eq!(web_chunks.len(), 2);
    assert_eq!(web_chunks.concat(), expected_blob());
    assert_eq!(contract.authority.range_read_count(), reads_before + 4);
    exercise_nested_blob_paths(client, contract).await?;

    let error = client
        .get_blob(blob_request(
            contract.token,
            contract.commit_id,
            b"README\xff.md",
            2,
        )?)
        .await
        .err()
        .ok_or("stale generation read a blob")?;
    assert_eq!(error.code(), Code::FailedPrecondition);
    let error = client
        .get_blob(blob_request(
            contract.token,
            contract.commit_id,
            b"missing",
            1,
        )?)
        .await
        .err()
        .ok_or("unreachable published blob was exposed")?;
    assert_eq!(error.code(), Code::NotFound);
    assert_eq!(contract.authority.range_read_count(), reads_before + 4);
    Ok(())
}

async fn exercise_nested_blob_paths(
    client: &mut SourceServiceClient<tonic::transport::Channel>,
    contract: &SourceContract<'_>,
) -> TestResult {
    let mut nested_stream = client
        .get_blob(blob_request(
            contract.token,
            contract.commit_id,
            b"docs/guide\xfe.txt",
            1,
        )?)
        .await?
        .into_inner();
    let mut nested = Vec::new();
    while let Some(response) = nested_stream.message().await? {
        nested.extend(response.data);
    }
    assert_eq!(nested, expected_blob());
    let web_nested = grpc_web_get_blob(
        contract.address,
        contract.token,
        contract.commit_id,
        b"docs/guide\xfe.txt",
        1,
    )
    .await?;
    assert_eq!(web_nested.concat(), expected_blob());
    for (path, code) in [
        (b"".as_slice(), Code::InvalidArgument),
        (b"docs".as_slice(), Code::InvalidArgument),
    ] {
        let error = client
            .get_blob(blob_request(contract.token, contract.commit_id, path, 1)?)
            .await
            .err()
            .ok_or("empty or wrong-kind blob path was accepted")?;
        assert_eq!(error.code(), code);
    }
    Ok(())
}

fn blob_request(
    token: &str,
    commit_id: forge_core::GitObjectId,
    path: &[u8],
    generation: i64,
) -> Result<Request<GetBlobRequest>, Box<dyn Error + Send + Sync>> {
    let mut request = Request::new(GetBlobRequest {
        repository_id: REPOSITORY_ID.to_string(),
        ref_name: "refs/heads/main".to_owned(),
        commit_id: commit_id.to_string(),
        generation,
        path: path.to_vec(),
    });
    request.set_timeout(Duration::from_secs(5));
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    Ok(request)
}

async fn grpc_web_get_blob(
    address: std::net::SocketAddr,
    token: &str,
    commit_id: forge_core::GitObjectId,
    path: &[u8],
    generation: i64,
) -> TestResult<Vec<Vec<u8>>> {
    let message = GetBlobRequest {
        repository_id: REPOSITORY_ID.to_string(),
        ref_name: "refs/heads/main".to_owned(),
        commit_id: commit_id.to_string(),
        generation,
        path: path.to_vec(),
    }
    .encode_to_vec();
    let (_headers, body) = grpc_web_call(address, token, "GetBlob", message, None).await?;
    decode_grpc_web_blob_chunks(&body)
}

fn decode_grpc_web_blob_chunks(body: &Bytes) -> TestResult<Vec<Vec<u8>>> {
    let mut chunks = Vec::new();
    let mut offset = 0;
    let mut status = None;
    while offset < body.len() {
        let flag = *body.get(offset).ok_or("gRPC-Web frame omitted its flag")?;
        let length = u32::from_be_bytes(
            body.get(offset + 1..offset + 5)
                .ok_or("gRPC-Web frame omitted its length")?
                .try_into()?,
        ) as usize;
        let start = offset.checked_add(5).ok_or("frame offset overflow")?;
        let end = start.checked_add(length).ok_or("frame length overflow")?;
        let payload = body.get(start..end).ok_or("gRPC-Web frame was truncated")?;
        offset = end;
        if flag & 0x80 == 0 {
            chunks.push(GetBlobResponse::decode(payload)?.data);
        } else {
            status = std::str::from_utf8(payload)?
                .lines()
                .find_map(|line| line.strip_prefix("grpc-status:"))
                .map(str::trim)
                .map(str::parse::<i32>)
                .transpose()?;
        }
    }
    if status.map(Code::from_i32) != Some(Code::Ok) {
        return Err("gRPC-Web blob stream did not finish successfully".into());
    }
    Ok(chunks)
}
