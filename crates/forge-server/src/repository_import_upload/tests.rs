use std::{error::Error, sync::Arc};

use crate::access_token::AccessTokenVerifier;
use crate::test_tokens::{TEST_AUDIENCE, TokenOptions, jwks_server, mint};
use forge_core::{GitObjectKind, MAX_IMPORT_SEGMENTS};
use forge_objects::{GitObject, encode_segment};
use forge_postgres::{
    ImportRef, StageImportRefPage, find_repository_import, import_ref_page_checksum, migrate,
    stage_import_ref_page, start_repository_import,
};
use forge_protocol::v1::{
    FinalizeRepositoryImportRequest, RepositoryImportRef, StageRepositoryImportRefsRequest,
    repository_import_service_client::RepositoryImportServiceClient,
};
use http_body_util::Full;
use hyper::{Request, StatusCode, body::Bytes, header};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use tokio::{
    net::TcpListener,
    sync::{Mutex, oneshot},
};
use tonic::{Request as GrpcRequest, metadata::MetadataValue};
use uuid::Uuid;

use super::{StageSegmentBytes, stage_segment_bytes};
use crate::{
    ControlAuthenticator, ObjectReader, ServerDatabases, ServerDependencies, Telemetry,
    repository_import_finalization::{
        FinalizeImport, ImportFinalizationError, finalize_repository_import,
    },
    serve_with_store,
    support::TestDatabase,
    test_store::{MemoryStore, StoreFault},
};

const ACTOR_ID: Uuid = Uuid::from_u128(0x4200_0000_0000_0000_0000_0000_0000_0001);
const REPOSITORY_ID: Uuid = Uuid::from_u128(0x5200_0000_0000_0000_0000_0000_0000_0001);
const ATTEMPT_ID: Uuid = Uuid::from_u128(0x6200_0000_0000_0000_0000_0000_0000_0001);
const REPLACEMENT_ATTEMPT_ID: Uuid = Uuid::from_u128(0x6200_0000_0000_0000_0000_0000_0000_0002);
const HYDRA_SUBJECT: &str = "segment-importer-subject";

#[test]
fn verified_segment_bytes_are_durable_before_the_receipt()
-> Result<(), Box<dyn Error + Send + Sync>> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(segment_upload_contract())
}

#[test]
fn authenticated_http_upload_is_idempotent() -> Result<(), Box<dyn Error + Send + Sync>> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(http_upload_contract())
}

#[test]
fn deterministic_validation_failure_releases_the_repository()
-> Result<(), Box<dyn Error + Send + Sync>> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(validation_failure_contract())
}

#[test]
fn missing_immutable_data_releases_the_repository() -> Result<(), Box<dyn Error + Send + Sync>> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(missing_immutable_data_contract())
}

async fn missing_immutable_data_contract() -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_import_repository(database.client()?).await?;
    start_repository_import(
        database.client_mut()?,
        ACTOR_ID,
        REPOSITORY_ID,
        ATTEMPT_ID,
        [0x62; 32],
    )
    .await?;
    let authority = MemoryStore::default();
    let command_database = Mutex::new(database.additional_client().await?);
    stage_invalid_import(&mut database, &command_database, &authority).await?;
    let missing_authority = authority.faulted(StoreFault::Read);
    assert!(matches!(
        finalize_repository_import(
            &command_database,
            &missing_authority,
            &FinalizeImport {
                actor_id: ACTOR_ID,
                repository_id: REPOSITORY_ID,
                attempt_id: ATTEMPT_ID,
                expected_segments: 1,
                expected_ref_pages: 1,
            },
        )
        .await,
        Err(ImportFinalizationError::Store(
            forge_objects::ObjectStoreError::NotFound
        ))
    ));
    drop(command_database);
    start_repository_import(
        database.client_mut()?,
        ACTOR_ID,
        REPOSITORY_ID,
        REPLACEMENT_ATTEMPT_ID,
        [0x63; 32],
    )
    .await?;
    assert_failed_import_is_invisible(database.client()?).await?;
    database.close().await
}

async fn validation_failure_contract() -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_import_repository(database.client()?).await?;
    start_repository_import(
        database.client_mut()?,
        ACTOR_ID,
        REPOSITORY_ID,
        ATTEMPT_ID,
        [0x62; 32],
    )
    .await?;
    let authority = MemoryStore::default();
    let command_database = Mutex::new(database.additional_client().await?);
    stage_invalid_import(&mut database, &command_database, &authority).await?;
    assert!(matches!(
        finalize_repository_import(
            &command_database,
            &authority,
            &FinalizeImport {
                actor_id: ACTOR_ID,
                repository_id: REPOSITORY_ID,
                attempt_id: ATTEMPT_ID,
                expected_segments: 1,
                expected_ref_pages: 1,
            },
        )
        .await,
        Err(ImportFinalizationError::InvalidRefs)
    ));
    drop(command_database);
    start_repository_import(
        database.client_mut()?,
        ACTOR_ID,
        REPOSITORY_ID,
        REPLACEMENT_ATTEMPT_ID,
        [0x63; 32],
    )
    .await?;
    assert_failed_import_is_invisible(database.client()?).await?;
    database.close().await
}

async fn stage_invalid_import(
    database: &mut TestDatabase,
    command_database: &Mutex<tokio_postgres::Client>,
    authority: &MemoryStore,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let blob = GitObject::new(GitObjectKind::Blob, b"invalid branch target\n".to_vec())?;
    let blob_id = *blob.id();
    stage_segment_bytes(
        command_database,
        authority,
        StageSegmentBytes {
            actor_id: ACTOR_ID,
            repository_id: REPOSITORY_ID,
            attempt_id: ATTEMPT_ID,
            position: 0,
            bytes: encode_segment(&[blob])?.into_bytes(),
        },
    )
    .await?;
    let refs = vec![ImportRef {
        name: forge_core::GitRefName::new("refs/heads/main".to_owned())?,
        object_id: blob_id,
    }];
    stage_import_ref_page(
        database.client_mut()?,
        &StageImportRefPage {
            actor_id: ACTOR_ID,
            repository_id: REPOSITORY_ID,
            attempt_id: ATTEMPT_ID,
            position: 0,
            checksum: import_ref_page_checksum(&refs),
            refs: &refs,
        },
    )
    .await?;
    Ok(())
}

async fn assert_failed_import_is_invisible(
    client: &tokio_postgres::Client,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let state: String = client
        .query_one(
            "SELECT state FROM publication_attempts WHERE id = $1",
            &[&ATTEMPT_ID],
        )
        .await?
        .try_get(0)?;
    assert_eq!(state, "failed");
    let published_refs: i64 = client
        .query_one(
            "SELECT COUNT(*) FROM repository_refs WHERE repository_id = $1",
            &[&REPOSITORY_ID],
        )
        .await?
        .try_get(0)?;
    assert_eq!(published_refs, 0);
    Ok(())
}

async fn http_upload_contract() -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_import_repository(database.client()?).await?;
    start_repository_import(
        database.client_mut()?,
        ACTOR_ID,
        REPOSITORY_ID,
        ATTEMPT_ID,
        [0x62; 32],
    )
    .await?;
    let jwks = jwks_server().await;
    let issuer = jwks.uri();
    let mut token_options = TokenOptions::defaults(&issuer, HYDRA_SUBJECT);
    token_options.aud = Some(TEST_AUDIENCE);
    let token = mint(&token_options)?;
    let authenticator = ControlAuthenticator::new(AccessTokenVerifier::new(
        &jwks.uri(),
        TEST_AUDIENCE,
        &format!("{}/.well-known/jwks.json", jwks.uri()),
    )?);
    let authority = Arc::new(MemoryStore::default());
    let cache = tempfile::tempdir()?;
    let reader = Arc::new(ObjectReader::new(cache.path(), 1_024, 4_096)?);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let reads = Arc::new(database.additional_client().await?);
    let publications = database.additional_client().await?;
    let (shutdown, shutdown_rx) = oneshot::channel();
    let server = tokio::spawn(serve_with_store(
        listener,
        async move { drop(shutdown_rx.await) },
        ServerDependencies::new(
            Telemetry::isolated_for_test(),
            ServerDatabases::new(reads, publications),
            Arc::clone(&authority),
            reader,
            authenticator,
            [7; 32],
        ),
    ));
    let (bytes, commit_id) = import_graph()?;
    upload_twice(address, &token, bytes).await?;

    let status =
        find_repository_import(database.client_mut()?, ACTOR_ID, REPOSITORY_ID, ATTEMPT_ID).await?;
    assert_eq!(status.segments().len(), 1);
    assert_eq!(authority.len().await, 1);
    finalize_import(address, &token, commit_id).await?;
    let _shutdown_result = shutdown.send(());
    server.await??;
    database.close().await
}

fn import_graph() -> Result<(Vec<u8>, forge_core::GitObjectId), forge_objects::SegmentError> {
    let blob = GitObject::new(GitObjectKind::Blob, b"route import\n".to_vec())?;
    let mut tree_body = b"100644 README.md\0".to_vec();
    tree_body.extend_from_slice(blob.id().as_bytes());
    let tree = GitObject::new(GitObjectKind::Tree, tree_body)?;
    let commit = GitObject::new(
        GitObjectKind::Commit,
        format!(
            "tree {}\nauthor Forge <forge@example.com> 0 +0000\ncommitter Forge <forge@example.com> 0 +0000\n\nimport\n",
            tree.id()
        )
        .into_bytes(),
    )?;
    let commit_id = *commit.id();
    Ok((
        encode_segment(&[blob, tree, commit])?.into_bytes(),
        commit_id,
    ))
}

async fn upload_twice(
    address: std::net::SocketAddr,
    token: &str,
    bytes: Vec<u8>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let client: Client<_, Full<Bytes>> = Client::builder(TokioExecutor::new()).build_http();
    let uri = format!(
        "http://{address}/imports/segment-importer/segment-project/{ATTEMPT_ID}/segments/0"
    );
    for _ in 0..2 {
        let response = client
            .request(
                Request::post(&uri)
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/x-forge-segment")
                    .body(Full::new(Bytes::from(bytes.clone())))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }
    Ok(())
}

async fn finalize_import(
    address: std::net::SocketAddr,
    token: &str,
    commit_id: forge_core::GitObjectId,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let refs = vec![ImportRef {
        name: forge_core::GitRefName::new("refs/heads/main".to_owned())?,
        object_id: commit_id,
    }];
    let mut grpc = RepositoryImportServiceClient::connect(format!("http://{address}")).await?;
    grpc.stage_repository_import_refs(authenticated(
        token,
        StageRepositoryImportRefsRequest {
            owner: "segment-importer".to_owned(),
            name: "segment-project".to_owned(),
            attempt_id: ATTEMPT_ID.to_string(),
            position: 0,
            checksum: import_ref_page_checksum(&refs).to_vec(),
            refs: vec![RepositoryImportRef {
                ref_name: refs[0].name.as_str().to_owned(),
                object_id: commit_id.to_string(),
            }],
        },
    )?)
    .await?;
    let finalized = grpc
        .finalize_repository_import(authenticated(
            token,
            FinalizeRepositoryImportRequest {
                owner: "segment-importer".to_owned(),
                name: "segment-project".to_owned(),
                attempt_id: ATTEMPT_ID.to_string(),
                segment_count: 1,
                ref_page_count: 1,
            },
        )?)
        .await?
        .into_inner();
    assert_eq!(finalized.generation, 1);
    assert_eq!(
        grpc.finalize_repository_import(authenticated(
            token,
            FinalizeRepositoryImportRequest {
                owner: "segment-importer".to_owned(),
                name: "segment-project".to_owned(),
                attempt_id: ATTEMPT_ID.to_string(),
                segment_count: 1,
                ref_page_count: 1,
            },
        )?)
        .await?
        .into_inner()
        .generation,
        1
    );
    Ok(())
}

fn authenticated<T>(
    token: &str,
    message: T,
) -> Result<GrpcRequest<T>, tonic::metadata::errors::InvalidMetadataValue> {
    let mut request = GrpcRequest::new(message);
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    Ok(request)
}

async fn segment_upload_contract() -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_import_repository(database.client()?).await?;
    start_repository_import(
        database.client_mut()?,
        ACTOR_ID,
        REPOSITORY_ID,
        ATTEMPT_ID,
        [0x62; 32],
    )
    .await?;
    let object = GitObject::new(GitObjectKind::Blob, b"resumable import\n".to_vec())?;
    let bytes = encode_segment(&[object])?.into_bytes();
    let authority = MemoryStore::default();
    let command_database = Mutex::new(database.additional_client().await?);

    let receipt = stage_segment_bytes(
        &command_database,
        &authority,
        StageSegmentBytes {
            actor_id: ACTOR_ID,
            repository_id: REPOSITORY_ID,
            attempt_id: ATTEMPT_ID,
            position: 0,
            bytes: bytes.clone(),
        },
    )
    .await?;

    assert_eq!(receipt.position(), 0);
    assert_eq!(receipt.object_count(), 1);
    assert_eq!(authority.len().await, 1);
    assert!(matches!(
        stage_segment_bytes(
            &command_database,
            &authority,
            StageSegmentBytes {
                actor_id: ACTOR_ID,
                repository_id: REPOSITORY_ID,
                attempt_id: ATTEMPT_ID,
                position: u16::try_from(MAX_IMPORT_SEGMENTS)?,
                bytes,
            },
        )
        .await,
        Err(super::ImportSegmentUploadError::Import(
            forge_postgres::RepositoryImportError::LimitExceeded { .. }
        ))
    ));
    assert_eq!(authority.len().await, 1);
    drop(command_database);
    database.close().await
}

async fn seed_import_repository(
    client: &tokio_postgres::Client,
) -> Result<(), tokio_postgres::Error> {
    client
        .execute(
            "INSERT INTO actors (id, kind, handle) VALUES ($1, 'human', 'segment-importer')",
            &[&ACTOR_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO repositories (id, object_format, owner_actor_id, name, default_ref_name) \
             VALUES ($1, 'sha1', $2, 'segment-project', 'refs/heads/main')",
            &[&REPOSITORY_ID, &ACTOR_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO repository_permissions (repository_id, actor_id, permission) \
             VALUES ($1, $2, 'write')",
            &[&REPOSITORY_ID, &ACTOR_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO hydra_identities (subject, actor_id) VALUES ($1, $2)",
            &[&HYDRA_SUBJECT, &ACTOR_ID],
        )
        .await?;
    Ok(())
}
