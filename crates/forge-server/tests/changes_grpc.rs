//! Native gRPC and gRPC-Web change contracts against real `PostgreSQL`.

#[path = "support/authenticated.rs"]
mod authenticated_support;
#[path = "support/change_fixture.rs"]
mod change_fixture;
#[path = "support/change_lifecycle.rs"]
mod change_lifecycle;
#[path = "support/grpc_web.rs"]
mod grpc_web_support;
#[path = "support/hydra_token.rs"]
mod hydra_token_support;
#[path = "support/protocol_listeners.rs"]
mod protocol_listener_support;
mod support;

use reqwest as _;
use std::{error::Error, sync::Arc};

use crate::support::token::{TEST_AUDIENCE, jwks_server};
use axum as _;
use base64 as _;
use forge_core::GitObjectId;
use forge_git as _;
use forge_postgres::migrate;
use forge_protocol::v1::{
    Change, ChangeIssueLink, ChangeIssueRelation, ChangeReviewDecision, ChangeSlice,
    ChangeSliceKind, ChangeState, CreateChangeRequest, CreateChangeResponse,
    CreateChangeReviewRequest, CreateChangeReviewResponse, GetChangeRequest, GetChangeResponse,
    ListChangeReviewsRequest, ListChangeReviewsResponse, ListChangesRequest, ListChangesResponse,
    MergeChangeRequest, MergeChangeResponse, SetChangeDependenciesRequest,
    SetChangeDependenciesResponse, SetChangeSlicesRequest, SetChangeSlicesResponse,
    change_service_client::ChangeServiceClient,
};
use futures_util as _;
use getrandom as _;
use hmac as _;
use http_body_util as _;
use hyper as _;
use hyper_util as _;
use moka as _;
use prometheus_client as _;
use prost::Message;
use serde_json as _;
use sha2 as _;
use tempfile as _;
use thiserror as _;
use tokio::sync::oneshot;
use tonic::Code;
use tonic_web as _;
use tracing as _;
use tracing_subscriber as _;
use url as _;
use uuid::Uuid;

use authenticated_support::authenticated;
use change_fixture::{hydra_token, hydra_token_for, publish, seed_repository};
use grpc_web_support::grpc_web_unary;
use protocol_listener_support::protocol_listeners;
use support::TestDatabase;

const ACTOR_ID: Uuid = Uuid::from_u128(0x4000_0000_0000_0000_0000_0000_0000_0321);
const REVIEWER_ID: Uuid = Uuid::from_u128(0x4000_0000_0000_0000_0000_0000_0000_0322);
const REPOSITORY_ID: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0321);
const IDEMPOTENCY_KEY: Uuid = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0321);
const HYDRA_SUBJECT: &str = "cluster-user-0321";
const REVIEWER_SUBJECT: &str = "cluster-user-0322";
const BASE_COMMIT_ID: GitObjectId = GitObjectId::from_sha1([1; 20]);
const HEAD_COMMIT_ID: GitObjectId = GitObjectId::from_sha1([2; 20]);
const MOVED_HEAD_COMMIT_ID: GitObjectId = GitObjectId::from_sha1([3; 20]);

#[test]
fn native_grpc_and_grpc_web_share_change_contracts() -> Result<(), Box<dyn Error + Send + Sync>> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(change_contract())
}

async fn change_contract() -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(&mut database).await?;
    let jwks = jwks_server().await;
    let token = hydra_token(&jwks.uri())?;
    let reviewer_token = hydra_token_for(&jwks.uri(), REVIEWER_SUBJECT)?;
    let authenticator = support::control_authenticator(&jwks.uri(), TEST_AUDIENCE)?;
    let server_database = Arc::new(database.additional_client().await?);
    let publication_database = database.additional_client().await?;
    let cache = tempfile::tempdir()?;
    let reader = Arc::new(forge_server::ObjectReader::new(cache.path(), 1_024, 4_096)?);
    let authority = support::unused_authority()?;
    let (http_listener, grpc_listener, address) = protocol_listeners().await?;
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let server = tokio::spawn(forge_server::serve_protocols(
        http_listener,
        grpc_listener,
        async move { drop(shutdown_rx.await) },
        forge_server::ServerDependencies::new(
            forge_server::Telemetry::install()?,
            forge_server::ServerDatabases::new(server_database, publication_database),
            authority,
            reader,
            authenticator,
            [7; 32],
        ),
    ));

    let mut client = ChangeServiceClient::connect(format!("http://{address}")).await?;
    let created = client
        .create_change(authenticated(
            &token,
            change_request(IDEMPOTENCY_KEY, "First change"),
        )?)
        .await?
        .into_inner()
        .change
        .ok_or("CreateChange omitted its change")?;
    assert_created_change(&created)?;

    prove_dependency_transport(&mut client, address, &token, created.number).await?;

    let web: CreateChangeResponse = grpc_web_unary(
        address,
        "forge.v1.ChangeService",
        "CreateChange",
        &token,
        change_request(IDEMPOTENCY_KEY, "First change").encode_to_vec(),
    )
    .await?;
    let replayed = web.change.ok_or("gRPC-Web replay omitted its change")?;
    assert_eq!(replayed.change_id, created.change_id);
    assert_eq!(replayed.number, 1);

    change_lifecycle::prove_lifecycle(&mut client, address, &token, &reviewer_token).await?;
    let advanced = advance_change(&mut database, &created).await?;
    prove_change_lookup(&mut client, address, &token, &advanced).await?;
    prove_review_transport(&mut client, address, &token, &advanced).await?;
    prove_change_listing(&mut client, address, &token).await?;
    let slice_number = prove_slice_transport(&mut client, address, &token).await?;
    prove_change_merge(
        &mut client,
        address,
        &token,
        &reviewer_token,
        slice_number,
        &mut database,
    )
    .await?;

    change_lifecycle::prove_landed(&mut client, &token).await?;
    let _shutdown_result = shutdown_tx.send(());
    server.await??;
    database.close().await
}

async fn prove_review_transport(
    client: &mut ChangeServiceClient<tonic::transport::Channel>,
    address: std::net::SocketAddr,
    token: &str,
    change: &Change,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let revision = change
        .revision
        .as_ref()
        .ok_or("change omitted its revision")?;
    let request = CreateChangeReviewRequest {
        idempotency_key: Uuid::from_u128(IDEMPOTENCY_KEY.as_u128() + 20).to_string(),
        owner: "alice".to_owned(),
        repository: "project".to_owned(),
        change_number: change.number,
        revision_number: revision.number,
        decision: ChangeReviewDecision::Comment.into(),
        body: "Author follow-up".to_owned(),
    };
    prove_review_rejections(client, token, &request).await?;
    let native = client
        .create_change_review(authenticated(token, request.clone())?)
        .await?
        .into_inner();
    let review = native
        .review
        .as_ref()
        .ok_or("review response omitted review")?;
    assert_eq!(review.change_id, change.change_id);
    assert_eq!(review.revision_number, revision.number);
    assert_eq!(review.reviewer, "alice");
    assert_eq!(review.decision, i32::from(ChangeReviewDecision::Comment));
    assert!(review.is_current);
    let web: CreateChangeReviewResponse = grpc_web_unary(
        address,
        "forge.v1.ChangeService",
        "CreateChangeReview",
        token,
        request.encode_to_vec(),
    )
    .await?;
    assert_eq!(web, native);
    let list_request = ListChangeReviewsRequest {
        owner: "alice".to_owned(),
        repository: "project".to_owned(),
        change_number: change.number,
        page_size: 100,
        page_token: String::new(),
    };
    let listed = client
        .list_change_reviews(authenticated(token, list_request.clone())?)
        .await?
        .into_inner();
    assert_eq!(listed.reviews.as_slice(), std::slice::from_ref(review));
    assert!(listed.next_page_token.is_empty());
    assert_eq!(
        listed.current_revision_number,
        change.revision.as_ref().ok_or("change revision")?.number
    );
    let web: ListChangeReviewsResponse = grpc_web_unary(
        address,
        "forge.v1.ChangeService",
        "ListChangeReviews",
        token,
        list_request.encode_to_vec(),
    )
    .await?;
    assert_eq!(web, listed);
    Ok(())
}

async fn prove_review_rejections(
    client: &mut ChangeServiceClient<tonic::transport::Channel>,
    token: &str,
    request: &CreateChangeReviewRequest,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let self_approval = client
        .create_change_review(authenticated(
            token,
            CreateChangeReviewRequest {
                idempotency_key: Uuid::from_u128(IDEMPOTENCY_KEY.as_u128() + 21).to_string(),
                decision: ChangeReviewDecision::Approve.into(),
                body: String::new(),
                ..request.clone()
            },
        )?)
        .await;
    let Err(self_approval) = self_approval else {
        return Err("an author approved their own change".into());
    };
    assert_eq!(self_approval.code(), Code::FailedPrecondition);
    let missing_body = client
        .create_change_review(authenticated(
            token,
            CreateChangeReviewRequest {
                idempotency_key: Uuid::from_u128(IDEMPOTENCY_KEY.as_u128() + 22).to_string(),
                body: String::new(),
                ..request.clone()
            },
        )?)
        .await;
    let Err(missing_body) = missing_body else {
        return Err("a comment without written feedback was accepted".into());
    };
    assert_eq!(missing_body.code(), Code::InvalidArgument);
    Ok(())
}

fn assert_created_change(created: &Change) -> Result<(), Box<dyn Error + Send + Sync>> {
    assert_eq!(created.number, 1);
    assert_eq!(created.state, i32::from(ChangeState::Open));
    let revision = created
        .revision
        .as_ref()
        .ok_or("change omitted its revision")?;
    assert_eq!(revision.base_ref_name, "refs/heads/main");
    assert_eq!(revision.base_commit_id, BASE_COMMIT_ID.to_string());
    assert_eq!(revision.head_ref_name, "refs/heads/feature/change");
    assert_eq!(revision.head_commit_id, HEAD_COMMIT_ID.to_string());
    Ok(())
}

async fn approve_slice(
    client: &mut ChangeServiceClient<tonic::transport::Channel>,
    token: &str,
    reviewer_token: &str,
    slice_number: u64,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let slice = client
        .get_change(authenticated(
            token,
            GetChangeRequest {
                owner: "alice".to_owned(),
                repository: "project".to_owned(),
                number: slice_number,
            },
        )?)
        .await?
        .into_inner()
        .change
        .ok_or("slice lookup omitted its change")?;
    client
        .create_change_review(authenticated(
            reviewer_token,
            CreateChangeReviewRequest {
                idempotency_key: Uuid::from_u128(IDEMPOTENCY_KEY.as_u128() + 32).to_string(),
                owner: "alice".to_owned(),
                repository: "project".to_owned(),
                change_number: slice_number,
                revision_number: slice.revision.ok_or("slice omitted its revision")?.number,
                decision: ChangeReviewDecision::Approve.into(),
                body: String::new(),
            },
        )?)
        .await?;
    Ok(())
}

async fn assert_parent_and_slice_landed(
    client: &mut ChangeServiceClient<tonic::transport::Channel>,
    token: &str,
    slice_number: u64,
    database: &TestDatabase,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    for (number, label) in [(1, "merged change"), (slice_number, "landed slice")] {
        let change = client
            .get_change(authenticated(
                token,
                GetChangeRequest {
                    owner: "alice".to_owned(),
                    repository: "project".to_owned(),
                    number,
                },
            )?)
            .await?
            .into_inner()
            .change
            .ok_or_else(|| format!("{label} lookup omitted its change"))?;
        assert_eq!(change.state, i32::from(ChangeState::Landed));
    }
    assert_durable_landing(database).await
}

async fn prove_change_merge(
    client: &mut ChangeServiceClient<tonic::transport::Channel>,
    address: std::net::SocketAddr,
    token: &str,
    reviewer_token: &str,
    slice_number: u64,
    database: &mut TestDatabase,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let request = MergeChangeRequest {
        idempotency_key: Uuid::from_u128(IDEMPOTENCY_KEY.as_u128() + 10).to_string(),
        owner: "alice".to_owned(),
        repository: "project".to_owned(),
        number: 1,
        expected_revision_number: 3,
    };
    prove_reader_cannot_start_merge(client, token, database, &request).await?;
    publish(
        database,
        "refs/heads/feature/change",
        Some(MOVED_HEAD_COMMIT_ID),
        BASE_COMMIT_ID,
        4,
    )
    .await?;
    let blocked = client
        .merge_change(authenticated(token, request.clone())?)
        .await;
    let Err(blocked) = blocked else {
        return Err("an unapproved required slice did not block its parent".into());
    };
    assert_eq!(blocked.code(), Code::FailedPrecondition);
    approve_slice(client, token, reviewer_token, slice_number).await?;
    let stale = MergeChangeRequest {
        expected_revision_number: 2,
        ..request.clone()
    };
    let Err(error) = client.merge_change(authenticated(token, stale)?).await else {
        return Err("a caller's stale revision must not land the latest revision".into());
    };
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert_eq!(error.message(), "change revision is stale");
    let invalid = MergeChangeRequest {
        expected_revision_number: 0,
        ..request.clone()
    };
    let Err(error) = client.merge_change(authenticated(token, invalid)?).await else {
        return Err("a merge without an explicit revision must be rejected".into());
    };
    assert_eq!(error.code(), Code::InvalidArgument);
    let merged = client
        .merge_change(authenticated(token, request.clone())?)
        .await?
        .into_inner();
    assert_eq!(merged.number, 1);
    assert_eq!(merged.revision_number, 3);
    assert_eq!(merged.head_commit_id, BASE_COMMIT_ID.to_string());
    assert_eq!(merged.generation, 5);

    let web: MergeChangeResponse = grpc_web_unary(
        address,
        "forge.v1.ChangeService",
        "MergeChange",
        token,
        request.encode_to_vec(),
    )
    .await?;
    assert_eq!(web, merged);
    assert_landing_audit(database).await?;
    assert_parent_and_slice_landed(client, token, slice_number, database).await?;
    Ok(())
}

async fn assert_landing_audit(database: &TestDatabase) -> Result<(), Box<dyn Error + Send + Sync>> {
    let rows = database
        .client()?
        .query(
            "SELECT outcome, reason FROM repository_audit_events \
             WHERE repository_id = $1 AND operation = 'change.land' \
             ORDER BY sequence",
            &[&REPOSITORY_ID],
        )
        .await?;
    let attempts = rows
        .iter()
        .map(|row| {
            Ok((
                row.try_get::<_, String>(0)?,
                row.try_get::<_, Option<String>>(1)?,
            ))
        })
        .collect::<Result<Vec<_>, tokio_postgres::Error>>()?;
    assert_eq!(
        attempts,
        [
            ("rejected".to_owned(), Some("not_open".to_owned())),
            ("rejected".to_owned(), Some("permission_denied".to_owned())),
            (
                "rejected".to_owned(),
                Some("required_slices_not_approved".to_owned()),
            ),
            ("rejected".to_owned(), Some("stale_revision".to_owned())),
            ("accepted".to_owned(), None),
            ("accepted".to_owned(), None),
        ]
    );
    Ok(())
}

async fn prove_dependency_transport(
    client: &mut ChangeServiceClient<tonic::transport::Channel>,
    address: std::net::SocketAddr,
    token: &str,
    number: u64,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let request = SetChangeDependenciesRequest {
        idempotency_key: Uuid::new_v4().to_string(),
        owner: "alice".to_owned(),
        repository: "project".to_owned(),
        number,
        dependency_numbers: Vec::new(),
    };
    let native = client
        .set_change_dependencies(authenticated(token, request.clone())?)
        .await?
        .into_inner();
    assert_eq!(
        native,
        SetChangeDependenciesResponse {
            number,
            dependency_numbers: Vec::new(),
        }
    );
    let web: SetChangeDependenciesResponse = grpc_web_unary(
        address,
        "forge.v1.ChangeService",
        "SetChangeDependencies",
        token,
        request.encode_to_vec(),
    )
    .await?;
    assert_eq!(web, native);
    Ok(())
}

async fn prove_slice_transport(
    client: &mut ChangeServiceClient<tonic::transport::Channel>,
    address: std::net::SocketAddr,
    token: &str,
) -> Result<u64, Box<dyn Error + Send + Sync>> {
    let slice = client
        .create_change(authenticated(
            token,
            change_request(
                Uuid::from_u128(IDEMPOTENCY_KEY.as_u128() + 30),
                "Required slice",
            ),
        )?)
        .await?
        .into_inner()
        .change
        .ok_or("slice creation omitted its change")?;
    let request = SetChangeSlicesRequest {
        idempotency_key: Uuid::from_u128(IDEMPOTENCY_KEY.as_u128() + 31).to_string(),
        owner: "alice".to_owned(),
        repository: "project".to_owned(),
        parent_number: 1,
        slices: vec![ChangeSlice {
            number: slice.number,
            kind: ChangeSliceKind::Required.into(),
        }],
    };
    let native = client
        .set_change_slices(authenticated(token, request.clone())?)
        .await?
        .into_inner();
    assert_eq!(native.parent_number, 1);
    assert_eq!(native.slices, request.slices);
    let web: SetChangeSlicesResponse = grpc_web_unary(
        address,
        "forge.v1.ChangeService",
        "SetChangeSlices",
        token,
        request.encode_to_vec(),
    )
    .await?;
    assert_eq!(web, native);
    let parent = client
        .get_change(authenticated(
            token,
            GetChangeRequest {
                owner: "alice".to_owned(),
                repository: "project".to_owned(),
                number: 1,
            },
        )?)
        .await?
        .into_inner()
        .change
        .ok_or("parent lookup omitted its change")?;
    assert_eq!(parent.slices, request.slices);
    let child = client
        .get_change(authenticated(
            token,
            GetChangeRequest {
                owner: "alice".to_owned(),
                repository: "project".to_owned(),
                number: slice.number,
            },
        )?)
        .await?
        .into_inner()
        .change
        .ok_or("slice lookup omitted its change")?;
    let slice_parent = child.slice_parent.ok_or("slice omitted its parent")?;
    assert_eq!(slice_parent.number, 1);
    assert_eq!(slice_parent.kind, i32::from(ChangeSliceKind::Required));
    Ok(slice.number)
}

async fn prove_reader_cannot_start_merge(
    client: &mut ChangeServiceClient<tonic::transport::Channel>,
    token: &str,
    database: &TestDatabase,
    request: &MergeChangeRequest,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    database
        .client()?
        .execute(
            "UPDATE repository_permissions SET permission = 'read' \
             WHERE repository_id = $1 AND actor_id = $2",
            &[&REPOSITORY_ID, &ACTOR_ID],
        )
        .await?;
    let Err(error) = client
        .merge_change(authenticated(token, request.clone())?)
        .await
    else {
        return Err("read-only actor merged a change".into());
    };
    assert_eq!(error.code(), Code::PermissionDenied);
    database
        .client()?
        .execute(
            "UPDATE repository_permissions SET permission = 'write' \
             WHERE repository_id = $1 AND actor_id = $2",
            &[&REPOSITORY_ID, &ACTOR_ID],
        )
        .await?;
    Ok(())
}

async fn assert_durable_landing(
    database: &TestDatabase,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let durable = database
        .client()?
        .query_one(
            "SELECT change.state, issue.state, ref.object_id, ref.generation, \
               COUNT(landing.change_id) \
             FROM changes AS change \
             JOIN change_issue_links AS link ON link.change_id = change.id \
             JOIN issues AS issue ON issue.id = link.issue_id \
             JOIN repository_refs AS ref \
               ON ref.repository_id = change.repository_id AND ref.name = 'refs/heads/main' \
             LEFT JOIN change_landings AS landing ON landing.change_id = change.id \
             WHERE change.repository_id = $1 AND change.number = 1 \
             GROUP BY change.state, issue.state, ref.object_id, ref.generation",
            &[&REPOSITORY_ID],
        )
        .await?;
    assert_eq!(durable.try_get::<_, &str>(0)?, "landed");
    assert_eq!(durable.try_get::<_, &str>(1)?, "closed");
    assert_eq!(durable.try_get::<_, &[u8]>(2)?, BASE_COMMIT_ID.as_bytes());
    assert_eq!(durable.try_get::<_, i64>(3)?, 5);
    assert_eq!(durable.try_get::<_, i64>(4)?, 1);
    Ok(())
}

async fn advance_change(
    database: &mut TestDatabase,
    created: &Change,
) -> Result<Change, Box<dyn Error + Send + Sync>> {
    publish(
        database,
        "refs/heads/feature/change",
        Some(HEAD_COMMIT_ID),
        MOVED_HEAD_COMMIT_ID,
        3,
    )
    .await?;
    let mut advanced = created.clone();
    let revision = advanced
        .revision
        .as_mut()
        .ok_or("created change omitted its revision")?;
    revision.number = 2;
    revision.head_commit_id = MOVED_HEAD_COMMIT_ID.to_string();
    revision.head_generation = 3;
    Ok(advanced)
}

async fn prove_change_listing(
    client: &mut ChangeServiceClient<tonic::transport::Channel>,
    address: std::net::SocketAddr,
    token: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    for (key, title) in [
        (
            Uuid::from_u128(IDEMPOTENCY_KEY.as_u128() + 1),
            "Second change",
        ),
        (
            Uuid::from_u128(IDEMPOTENCY_KEY.as_u128() + 2),
            "Third change",
        ),
    ] {
        client
            .create_change(authenticated(token, change_request(key, title))?)
            .await?;
    }

    let first = client
        .list_changes(authenticated(token, list_request(2, String::new()))?)
        .await?
        .into_inner();
    assert_eq!(
        first
            .changes
            .iter()
            .map(|change| (change.number, change.title.as_str()))
            .collect::<Vec<_>>(),
        [(3, "Third change"), (2, "Second change")]
    );
    assert_eq!(first.next_page_token, "2");
    let latest = first.changes.first().ok_or("change list was empty")?;
    assert_eq!(latest.base_ref_name, "refs/heads/main");
    assert_eq!(latest.head_ref_name, "refs/heads/feature/change");

    let web: ListChangesResponse = grpc_web_unary(
        address,
        "forge.v1.ChangeService",
        "ListChanges",
        token,
        list_request(2, String::new()).encode_to_vec(),
    )
    .await?;
    assert_eq!(web, first);

    client
        .create_change(authenticated(
            token,
            change_request(
                Uuid::from_u128(IDEMPOTENCY_KEY.as_u128() + 3),
                "Fourth change",
            ),
        )?)
        .await?;
    let second = client
        .list_changes(authenticated(
            token,
            list_request(2, first.next_page_token),
        )?)
        .await?
        .into_inner();
    assert_eq!(
        second
            .changes
            .iter()
            .map(|change| change.number)
            .collect::<Vec<_>>(),
        [1]
    );
    assert!(second.next_page_token.is_empty());

    for request in [
        list_request(101, String::new()),
        list_request(2, "bad".to_owned()),
    ] {
        let Err(error) = client.list_changes(authenticated(token, request)?).await else {
            return Err("invalid change-list pagination was accepted".into());
        };
        assert_eq!(error.code(), Code::InvalidArgument);
    }
    Ok(())
}

async fn prove_change_lookup(
    client: &mut ChangeServiceClient<tonic::transport::Channel>,
    address: std::net::SocketAddr,
    token: &str,
    created: &Change,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let viewed = client
        .get_change(authenticated(
            token,
            GetChangeRequest {
                owner: "alice".to_owned(),
                repository: "project".to_owned(),
                number: 1,
            },
        )?)
        .await?
        .into_inner()
        .change
        .ok_or("GetChange omitted its change")?;
    assert_eq!(&viewed, created);
    let web_view: GetChangeResponse = grpc_web_unary(
        address,
        "forge.v1.ChangeService",
        "GetChange",
        token,
        GetChangeRequest {
            owner: "alice".to_owned(),
            repository: "project".to_owned(),
            number: 1,
        }
        .encode_to_vec(),
    )
    .await?;
    assert_eq!(web_view.change.as_ref(), Some(created));
    Ok(())
}

fn change_request(idempotency_key: Uuid, title: &str) -> CreateChangeRequest {
    CreateChangeRequest {
        idempotency_key: idempotency_key.to_string(),
        owner: "alice".to_owned(),
        repository: "project".to_owned(),
        title: title.to_owned(),
        body: "Details".to_owned(),
        base_ref_name: String::new(),
        head_ref_name: "refs/heads/feature/change".to_owned(),
        issue_links: vec![ChangeIssueLink {
            issue_number: 1,
            relation: ChangeIssueRelation::Closes.into(),
        }],
    }
}

fn list_request(page_size: u32, page_token: String) -> ListChangesRequest {
    ListChangesRequest {
        owner: "alice".to_owned(),
        repository: "project".to_owned(),
        page_size,
        page_token,
    }
}
