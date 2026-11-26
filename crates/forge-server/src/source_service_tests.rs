use std::{error::Error, sync::Arc, time::Duration};

use crate::access_token::AccessTokenVerifier;
use crate::test_tokens::{TEST_AUDIENCE, TokenOptions, jwks_server, mint};
use forge_core::GitRefName;
use forge_postgres::migrate;
use forge_protocol::v1::{
    CompareCommitsRequest, CompareCommitsResponse, GetCommitRequest, GetCommitResponse,
    GetTreeRequest, GetTreeResponse, ListCommitsRequest, ListCommitsResponse, TreeEntryKind,
    source_service_client::SourceServiceClient,
};
use hyper::body::Bytes;
use prost::Message;
use tokio::{net::TcpListener, sync::oneshot};
use tonic::{Code, Request, metadata::MetadataValue};
use uuid::Uuid;

use self::fixtures::{SourceGraph, expected_blob, graph_with_unreachable_objects};
use self::grpc_web::grpc_web_call;
use super::{
    ObjectReader, PublishObjects, PublishRefUpdate, ServerDatabases, ServerDependencies, Telemetry,
    publication_workflow::publish_with_store, serve_with_store, support::TestDatabase,
    test_store::MemoryStore,
};

mod blob_contract;
mod fixtures;
mod grpc_web;

use self::blob_contract::exercise_blob_api;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

struct SourceContract<'a> {
    address: std::net::SocketAddr,
    authority: &'a MemoryStore,
    token: &'a str,
    commit_id: forge_core::GitObjectId,
    tree_id: forge_core::GitObjectId,
    parent_commit_id: forge_core::GitObjectId,
    unreachable_commit_id: forge_core::GitObjectId,
}

const REPOSITORY_ID: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0121);
const ACTOR_ID: Uuid = Uuid::from_u128(0x4000_0000_0000_0000_0000_0000_0000_0121);
const ATTEMPT_ID: Uuid = Uuid::from_u128(0x2000_0000_0000_0000_0000_0000_0000_0121);
const SEGMENT_ID: Uuid = Uuid::from_u128(0x3000_0000_0000_0000_0000_0000_0000_0121);
const HYDRA_SUBJECT: &str = "cluster-user-0121";

#[test]
fn native_grpc_and_grpc_web_read_and_compare_pinned_source() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(source_query_contract())
}

async fn source_query_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository_and_access(database.client()?).await?;
    let jwks = jwks_server().await;
    let issuer = jwks.uri();
    let token_options = TokenOptions::defaults(&issuer, HYDRA_SUBJECT);
    let token = mint(&token_options)?;
    let authenticator = super::ControlAuthenticator::new(AccessTokenVerifier::new(
        &jwks.uri(),
        TEST_AUDIENCE,
        &format!("{}/.well-known/jwks.json", jwks.uri()),
    )?);
    let SourceGraph {
        objects,
        commit_id,
        tree_id,
        parent_commit_id,
        unreachable_commit_id,
    } = graph_with_unreachable_objects()?;
    let authority = Arc::new(MemoryStore::default());
    publish_with_store(
        database.client_mut()?,
        authority.as_ref(),
        PublishObjects {
            repository_id: REPOSITORY_ID,
            attempt_id: ATTEMPT_ID,
            receipt_actor_id: Some(ACTOR_ID),
            segment_id: SEGMENT_ID,
            updates: vec![PublishRefUpdate {
                ref_name: GitRefName::new("refs/heads/main".to_owned())?,
                expected_object_id: None,
                new_object_id: Some(commit_id),
            }],
            objects,
        },
    )
    .await?;

    let cache = tempfile::tempdir()?;
    let reader = Arc::new(ObjectReader::new(
        cache.path(),
        1_024 * 1_024,
        1_024 * 1_024,
    )?);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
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
            authenticator,
            [7; 32],
        ),
    ));

    exercise_source_api(
        &SourceContract {
            address,
            authority: &authority,
            token: &token,
            commit_id,
            tree_id,
            parent_commit_id,
            unreachable_commit_id,
        },
        &mut database,
    )
    .await?;

    let _shutdown_result = shutdown_tx.send(());
    server.await??;
    database.close().await
}

async fn exercise_source_api(
    contract: &SourceContract<'_>,
    database: &mut TestDatabase,
) -> TestResult {
    let reads_before = contract.authority.range_read_count();
    let mut client = SourceServiceClient::connect(format!("http://{}", contract.address)).await?;
    let response = client
        .get_commit(commit_request(contract.token, contract.commit_id)?)
        .await?
        .into_inner();
    assert_commit(
        &response,
        contract.commit_id,
        contract.tree_id,
        contract.parent_commit_id,
    );
    assert_eq!(contract.authority.range_read_count(), reads_before + 1);

    let web_response =
        grpc_web_get_commit(contract.address, contract.token, contract.commit_id).await?;
    assert_commit(
        &web_response,
        contract.commit_id,
        contract.tree_id,
        contract.parent_commit_id,
    );
    assert_eq!(contract.authority.range_read_count(), reads_before + 1);
    exercise_tree_api(&mut client, contract, reads_before).await?;
    assert_eq!(contract.authority.range_read_count(), reads_before + 3);
    exercise_blob_api(&mut client, contract, reads_before).await?;
    let comparison = client
        .compare_commits(compare_request(contract.token, contract.commit_id, 1, 1)?)
        .await?
        .into_inner();
    assert_eq!(comparison.base_commit_id, contract.commit_id.to_string());
    assert_eq!(comparison.head_commit_id, contract.commit_id.to_string());
    assert!(comparison.changes.is_empty());
    let comparison = grpc_web_compare(contract.address, contract.token, contract.commit_id).await?;
    assert!(comparison.changes.is_empty());
    let error = client
        .compare_commits(compare_request(contract.token, contract.commit_id, 2, 1)?)
        .await
        .err()
        .ok_or("stale generation compared commits")?;
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert_eq!(
        grpc_web_error_code(contract.address, contract.token, contract.commit_id, "0n").await?,
        Code::DeadlineExceeded
    );
    assert_eq!(contract.authority.range_read_count(), reads_before + 4);

    let error = client
        .get_commit(commit_request("not-a-jwt", contract.commit_id)?)
        .await
        .err()
        .ok_or("invalid credential read a commit")?;
    assert_eq!(error.code(), Code::Unauthenticated);
    assert_eq!(contract.authority.range_read_count(), reads_before + 4);
    let error = client
        .get_commit(commit_request(
            contract.token,
            contract.unreachable_commit_id,
        )?)
        .await
        .err()
        .ok_or("unreachable published commit was exposed")?;
    assert_eq!(error.code(), Code::NotFound);
    assert_eq!(contract.authority.range_read_count(), reads_before + 4);

    assert_invalid_commit_requests(&mut client, contract.token, contract.commit_id).await?;
    assert_eq!(contract.authority.range_read_count(), reads_before + 4);
    exercise_commit_history(&mut client, contract, database).await?;
    Ok(())
}

async fn exercise_commit_history(
    client: &mut SourceServiceClient<tonic::transport::Channel>,
    contract: &SourceContract<'_>,
    database: &mut TestDatabase,
) -> TestResult {
    let first = client
        .list_commits(history_request(contract.token, 1, "")?)
        .await?
        .into_inner();
    assert_eq!(first.head_commit_id, contract.commit_id.to_string());
    assert_eq!(first.generation, 1);
    assert_eq!(first.commits.len(), 1);
    assert_eq!(first.commits[0].commit_id, contract.commit_id.to_string());
    assert!(!first.next_page_token.is_empty());

    publish_with_store(
        database.client_mut()?,
        contract.authority,
        PublishObjects {
            repository_id: REPOSITORY_ID,
            attempt_id: Uuid::new_v4(),
            receipt_actor_id: Some(ACTOR_ID),
            segment_id: Uuid::new_v4(),
            updates: vec![PublishRefUpdate {
                ref_name: GitRefName::new("refs/heads/main".to_owned())?,
                expected_object_id: Some(contract.commit_id),
                new_object_id: Some(contract.parent_commit_id),
            }],
            objects: Vec::new(),
        },
    )
    .await?;

    let second = client
        .list_commits(history_request(contract.token, 1, &first.next_page_token)?)
        .await?
        .into_inner();
    assert_eq!(second.head_commit_id, contract.commit_id.to_string());
    assert_eq!(second.generation, 1);
    assert_eq!(second.commits.len(), 1);
    assert_eq!(
        second.commits[0].commit_id,
        contract.parent_commit_id.to_string()
    );
    assert!(second.next_page_token.is_empty());

    let web: ListCommitsResponse = grpc_web_history(contract.address, contract.token).await?;
    assert_eq!(web.head_commit_id, contract.parent_commit_id.to_string());
    assert_eq!(web.generation, 2);
    Ok(())
}

fn history_request(
    token: &str,
    page_size: u32,
    page_token: &str,
) -> Result<Request<ListCommitsRequest>, Box<dyn Error + Send + Sync>> {
    let mut request = Request::new(ListCommitsRequest {
        owner: "test-owner".to_owned(),
        repository: format!("repository-{REPOSITORY_ID}"),
        ref_name: "refs/heads/main".to_owned(),
        page_size,
        page_token: page_token.to_owned(),
    });
    request.set_timeout(Duration::from_secs(5));
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    Ok(request)
}

async fn grpc_web_history(
    address: std::net::SocketAddr,
    token: &str,
) -> TestResult<ListCommitsResponse> {
    let message = ListCommitsRequest {
        owner: "test-owner".to_owned(),
        repository: format!("repository-{REPOSITORY_ID}"),
        ref_name: "refs/heads/main".to_owned(),
        page_size: 1,
        page_token: String::new(),
    }
    .encode_to_vec();
    let (_headers, body) = grpc_web_call(address, token, "ListCommits", message, None).await?;
    decode_grpc_web_message(&body)
}

async fn grpc_web_compare(
    address: std::net::SocketAddr,
    token: &str,
    commit_id: forge_core::GitObjectId,
) -> TestResult<CompareCommitsResponse> {
    let message = CompareCommitsRequest {
        repository_id: REPOSITORY_ID.to_string(),
        base_ref_name: "refs/heads/main".to_owned(),
        base_commit_id: commit_id.to_string(),
        base_generation: 1,
        head_ref_name: "refs/heads/main".to_owned(),
        head_commit_id: commit_id.to_string(),
        head_generation: 1,
    }
    .encode_to_vec();
    let (_headers, body) = grpc_web_call(address, token, "CompareCommits", message, None).await?;
    decode_grpc_web_message(&body)
}

fn compare_request(
    token: &str,
    commit_id: forge_core::GitObjectId,
    base_generation: i64,
    head_generation: i64,
) -> Result<Request<CompareCommitsRequest>, Box<dyn Error + Send + Sync>> {
    let mut request = Request::new(CompareCommitsRequest {
        repository_id: REPOSITORY_ID.to_string(),
        base_ref_name: "refs/heads/main".to_owned(),
        base_commit_id: commit_id.to_string(),
        base_generation,
        head_ref_name: "refs/heads/main".to_owned(),
        head_commit_id: commit_id.to_string(),
        head_generation,
    });
    request.set_timeout(Duration::from_secs(5));
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    Ok(request)
}

async fn exercise_tree_api(
    client: &mut SourceServiceClient<tonic::transport::Channel>,
    contract: &SourceContract<'_>,
    reads_before: usize,
) -> TestResult {
    let error = client
        .get_tree(tree_request(contract.token, contract.commit_id, 2)?)
        .await
        .err()
        .ok_or("stale generation read a tree")?;
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert_eq!(contract.authority.range_read_count(), reads_before + 1);
    let tree = client
        .get_tree(tree_request(contract.token, contract.commit_id, 1)?)
        .await?
        .into_inner();
    assert_tree(&tree, contract.commit_id, contract.tree_id);
    assert_eq!(contract.authority.range_read_count(), reads_before + 2);
    let web_tree =
        grpc_web_get_tree(contract.address, contract.token, contract.commit_id, 1).await?;
    assert_tree(&web_tree, contract.commit_id, contract.tree_id);
    assert_eq!(contract.authority.range_read_count(), reads_before + 2);
    let nested = client
        .get_tree(tree_request_at(
            contract.token,
            contract.commit_id,
            1,
            b"docs".to_vec(),
        )?)
        .await?
        .into_inner();
    assert_eq!(nested.path, b"docs");
    assert_eq!(nested.entries.len(), 1);
    assert_eq!(nested.entries[0].name, b"guide\xfe.txt");
    let web_nested = grpc_web_get_tree_at(
        contract.address,
        contract.token,
        contract.commit_id,
        1,
        b"docs".to_vec(),
    )
    .await?;
    assert_eq!(web_nested, nested);
    for (path, code) in [
        (b"docs/../secret".as_slice(), Code::InvalidArgument),
        (b"README\xff.md".as_slice(), Code::InvalidArgument),
    ] {
        let error = client
            .get_tree(tree_request_at(
                contract.token,
                contract.commit_id,
                1,
                path.to_vec(),
            )?)
            .await
            .err()
            .ok_or("hostile or wrong-kind tree path was accepted")?;
        assert_eq!(error.code(), code);
    }
    let error = client
        .get_tree(tree_request(contract.token, contract.commit_id, 0)?)
        .await
        .err()
        .ok_or("nonpositive generation read a tree")?;
    assert_eq!(error.code(), Code::InvalidArgument);
    assert_eq!(contract.authority.range_read_count(), reads_before + 3);
    let error = client
        .get_tree(tree_request("not-a-jwt", contract.commit_id, 1)?)
        .await
        .err()
        .ok_or("invalid credential read a tree")?;
    assert_eq!(error.code(), Code::Unauthenticated);
    assert_eq!(contract.authority.range_read_count(), reads_before + 3);
    Ok(())
}

async fn assert_invalid_commit_requests(
    client: &mut SourceServiceClient<tonic::transport::Channel>,
    token: &str,
    commit_id: forge_core::GitObjectId,
) -> TestResult {
    for (request, code) in [
        (
            raw_request(
                token,
                "not-a-uuid",
                "refs/heads/main",
                &commit_id.to_string(),
            )?,
            Code::InvalidArgument,
        ),
        (
            raw_request(token, &REPOSITORY_ID.to_string(), "refs/heads/main", "abcd")?,
            Code::InvalidArgument,
        ),
        (
            raw_request(
                token,
                &REPOSITORY_ID.to_string(),
                "HEAD",
                &commit_id.to_string(),
            )?,
            Code::InvalidArgument,
        ),
        (
            raw_request(
                token,
                &REPOSITORY_ID.to_string(),
                "refs/heads/missing",
                &commit_id.to_string(),
            )?,
            Code::NotFound,
        ),
    ] {
        let error = client
            .get_commit(request)
            .await
            .err()
            .ok_or("invalid source request was accepted")?;
        assert_eq!(error.code(), code);
    }
    Ok(())
}

async fn grpc_web_get_tree(
    address: std::net::SocketAddr,
    token: &str,
    commit_id: forge_core::GitObjectId,
    generation: i64,
) -> TestResult<GetTreeResponse> {
    grpc_web_get_tree_at(address, token, commit_id, generation, Vec::new()).await
}

async fn grpc_web_get_tree_at(
    address: std::net::SocketAddr,
    token: &str,
    commit_id: forge_core::GitObjectId,
    generation: i64,
    path: Vec<u8>,
) -> TestResult<GetTreeResponse> {
    let message = GetTreeRequest {
        repository_id: REPOSITORY_ID.to_string(),
        ref_name: "refs/heads/main".to_owned(),
        commit_id: commit_id.to_string(),
        generation,
        path,
    }
    .encode_to_vec();
    let (_headers, body) = grpc_web_call(address, token, "GetTree", message, None).await?;
    decode_grpc_web_message(&body)
}

fn decode_grpc_web_message<M>(body: &Bytes) -> TestResult<M>
where
    M: Message + Default,
{
    let length = u32::from_be_bytes(
        body.get(1..5)
            .ok_or("gRPC-Web response omitted its frame")?
            .try_into()?,
    ) as usize;
    let message = body
        .get(
            5..5_usize
                .checked_add(length)
                .ok_or("response length overflow")?,
        )
        .ok_or("gRPC-Web response was truncated")?;
    Ok(M::decode(message)?)
}

fn assert_commit(
    response: &GetCommitResponse,
    commit_id: forge_core::GitObjectId,
    tree_id: forge_core::GitObjectId,
    parent_commit_id: forge_core::GitObjectId,
) {
    assert_eq!(response.commit_id, commit_id.to_string());
    assert_eq!(response.ref_name, "refs/heads/main");
    assert_eq!(response.generation, 1);
    assert_eq!(response.tree_id, tree_id.to_string());
    assert_eq!(response.parent_ids, [parent_commit_id.to_string()]);
    let author = response.author.as_ref();
    assert_eq!(
        author.map(|signature| signature.name.as_slice()),
        Some(b"A\xffuthor".as_slice())
    );
    assert_eq!(author.map(|signature| signature.timestamp_seconds), Some(7));
    assert_eq!(
        response
            .committer
            .as_ref()
            .map(|signature| signature.timezone_offset_seconds),
        Some(-9_000)
    );
    assert_eq!(response.encoding.as_deref(), Some(b"ISO-8859-1".as_slice()));
    assert_eq!(response.message, b"source message \xff\n");
}

fn assert_tree(
    response: &GetTreeResponse,
    commit_id: forge_core::GitObjectId,
    tree_id: forge_core::GitObjectId,
) {
    assert_eq!(response.commit_id, commit_id.to_string());
    assert_eq!(response.ref_name, "refs/heads/main");
    assert_eq!(response.generation, 1);
    assert_eq!(response.tree_id, tree_id.to_string());
    assert!(
        response
            .entries
            .iter()
            .all(|entry| entry.object_id.parse::<forge_core::GitObjectId>().is_ok())
    );
    let entries = response
        .entries
        .iter()
        .map(|entry| (entry.name.as_slice(), entry.kind, entry.mode))
        .collect::<Vec<_>>();
    assert_eq!(
        entries,
        vec![
            (
                b"README\xff.md".as_slice(),
                TreeEntryKind::Blob as i32,
                0o100_644
            ),
            (b"bin".as_slice(), TreeEntryKind::Blob as i32, 0o100_755),
            (b"docs".as_slice(), TreeEntryKind::Tree as i32, 0o040_000),
            (b"link".as_slice(), TreeEntryKind::Blob as i32, 0o120_000),
            (
                b"module".as_slice(),
                TreeEntryKind::Commit as i32,
                0o160_000
            ),
        ]
    );
    assert_eq!(response.entries[4].object_id, "11".repeat(20));
}

fn commit_request(
    token: &str,
    commit_id: forge_core::GitObjectId,
) -> Result<Request<GetCommitRequest>, Box<dyn Error + Send + Sync>> {
    raw_request(
        token,
        &REPOSITORY_ID.to_string(),
        "refs/heads/main",
        &commit_id.to_string(),
    )
}

fn tree_request(
    token: &str,
    commit_id: forge_core::GitObjectId,
    generation: i64,
) -> Result<Request<GetTreeRequest>, Box<dyn Error + Send + Sync>> {
    tree_request_at(token, commit_id, generation, Vec::new())
}

fn tree_request_at(
    token: &str,
    commit_id: forge_core::GitObjectId,
    generation: i64,
    path: Vec<u8>,
) -> Result<Request<GetTreeRequest>, Box<dyn Error + Send + Sync>> {
    let mut request = Request::new(GetTreeRequest {
        repository_id: REPOSITORY_ID.to_string(),
        ref_name: "refs/heads/main".to_owned(),
        commit_id: commit_id.to_string(),
        generation,
        path,
    });
    request.set_timeout(Duration::from_secs(5));
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    Ok(request)
}

fn raw_request(
    token: &str,
    repository_id: &str,
    ref_name: &str,
    commit_id: &str,
) -> Result<Request<GetCommitRequest>, Box<dyn Error + Send + Sync>> {
    let mut request = Request::new(GetCommitRequest {
        repository_id: repository_id.to_owned(),
        ref_name: ref_name.to_owned(),
        commit_id: commit_id.to_owned(),
    });
    request.set_timeout(Duration::from_secs(5));
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    Ok(request)
}

async fn grpc_web_get_commit(
    address: std::net::SocketAddr,
    token: &str,
    commit_id: forge_core::GitObjectId,
) -> TestResult<GetCommitResponse> {
    let message = GetCommitRequest {
        repository_id: REPOSITORY_ID.to_string(),
        ref_name: "refs/heads/main".to_owned(),
        commit_id: commit_id.to_string(),
    }
    .encode_to_vec();
    let (_headers, body) = grpc_web_call(address, token, "GetCommit", message, None).await?;
    decode_grpc_web_message(&body)
}

async fn grpc_web_error_code(
    address: std::net::SocketAddr,
    token: &str,
    commit_id: forge_core::GitObjectId,
    timeout: &str,
) -> TestResult<Code> {
    let message = GetCommitRequest {
        repository_id: REPOSITORY_ID.to_string(),
        ref_name: "refs/heads/main".to_owned(),
        commit_id: commit_id.to_string(),
    }
    .encode_to_vec();
    let (headers, body) =
        grpc_web_call(address, token, "GetCommit", message, Some(timeout)).await?;
    grpc_web_status(&headers, &body)
}

fn grpc_web_status(headers: &hyper::HeaderMap, body: &Bytes) -> TestResult<Code> {
    if let Some(status) = headers.get("grpc-status") {
        return Ok(Code::from_i32(status.to_str()?.parse()?));
    }
    let trailer_start = body
        .iter()
        .position(|byte| byte & 0x80 != 0)
        .ok_or("gRPC-Web response omitted its trailer frame")?;
    let length = u32::from_be_bytes(
        body.get(trailer_start + 1..trailer_start + 5)
            .ok_or("gRPC-Web trailer omitted its length")?
            .try_into()?,
    ) as usize;
    let trailers = std::str::from_utf8(
        body.get(trailer_start + 5..trailer_start + 5 + length)
            .ok_or("gRPC-Web trailer was truncated")?,
    )?;
    let status = trailers
        .lines()
        .find_map(|line| line.strip_prefix("grpc-status:"))
        .ok_or("gRPC-Web trailer omitted grpc-status")?
        .trim()
        .parse::<i32>()?;
    Ok(Code::from_i32(status))
}

async fn seed_repository_and_access(client: &tokio_postgres::Client) -> TestResult {
    crate::test_support::insert_test_repository(client, REPOSITORY_ID).await?;
    client
        .execute(
            "INSERT INTO actors (id, kind, handle) VALUES ($1, 'human', 'source-reader')",
            &[&ACTOR_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO hydra_identities (subject, actor_id) VALUES ($1, $2)",
            &[&HYDRA_SUBJECT, &ACTOR_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO repository_permissions (repository_id, actor_id, permission) \
             VALUES ($1, $2, 'read')",
            &[&REPOSITORY_ID, &ACTOR_ID],
        )
        .await?;
    Ok(())
}
