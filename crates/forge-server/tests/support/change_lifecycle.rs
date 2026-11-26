//! Real native/gRPC-Web lifecycle authorization and replay.
use super::{authenticated, grpc_web_unary};
use forge_protocol::v1::{
    ChangeReviewDecision, ChangeState, CreateChangeReviewRequest, GetChangeRequest,
    MergeChangeRequest, SetChangeStateRequest, SetChangeStateResponse,
    change_service_client::ChangeServiceClient,
};
use prost::Message;
use std::{error::Error, net::SocketAddr};
use tonic::{Code, transport::Channel};
use uuid::Uuid;
type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

pub(super) async fn prove_lifecycle(
    client: &mut ChangeServiceClient<Channel>,
    address: SocketAddr,
    token: &str,
    reader: &str,
) -> TestResult {
    let close = request(ChangeState::Closed);
    let denied = client
        .set_change_state(authenticated(reader, close.clone())?)
        .await;
    assert_eq!(
        denied.err().ok_or("reader close succeeded")?.code(),
        Code::NotFound
    );
    for state in [0, 2, 99] {
        let rejected = client
            .set_change_state(authenticated(
                token,
                SetChangeStateRequest {
                    state,
                    ..close.clone()
                },
            )?)
            .await;
        assert_eq!(
            rejected.err().ok_or("invalid state succeeded")?.code(),
            Code::InvalidArgument
        );
    }
    let native = client
        .set_change_state(authenticated(token, close.clone())?)
        .await?
        .into_inner();
    assert_eq!(native.state, ChangeState::Closed as i32);
    let web: SetChangeStateResponse = grpc_web_unary(
        address,
        "forge.v1.ChangeService",
        "SetChangeState",
        token,
        close.encode_to_vec(),
    )
    .await?;
    assert_eq!(web, native);
    prove_closed_mutations(client, token).await?;
    let reopen = request(ChangeState::Open);
    let reopened: SetChangeStateResponse = grpc_web_unary(
        address,
        "forge.v1.ChangeService",
        "SetChangeState",
        token,
        reopen.encode_to_vec(),
    )
    .await?;
    assert_eq!(reopened.state, ChangeState::Open as i32);
    client
        .set_change_state(authenticated(token, close)?)
        .await?;
    let current = client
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
        .ok_or("no change")?;
    assert_eq!(current.state, ChangeState::Open as i32);
    Ok(())
}

pub(super) async fn prove_landed(
    client: &mut ChangeServiceClient<Channel>,
    token: &str,
) -> TestResult {
    for state in [ChangeState::Open, ChangeState::Closed] {
        let result = client
            .set_change_state(authenticated(token, request(state))?)
            .await;
        assert_eq!(
            result
                .err()
                .ok_or("landed state mutation succeeded")?
                .code(),
            Code::FailedPrecondition
        );
    }
    Ok(())
}

fn request(state: ChangeState) -> SetChangeStateRequest {
    SetChangeStateRequest {
        owner: "alice".to_owned(),
        repository: "project".to_owned(),
        change_number: 1,
        idempotency_key: Uuid::new_v4().to_string(),
        state: state as i32,
    }
}

async fn prove_closed_mutations(
    client: &mut ChangeServiceClient<Channel>,
    token: &str,
) -> TestResult {
    let review = client
        .create_change_review(authenticated(
            token,
            CreateChangeReviewRequest {
                owner: "alice".to_owned(),
                repository: "project".to_owned(),
                change_number: 1,
                revision_number: 1,
                idempotency_key: Uuid::new_v4().to_string(),
                decision: ChangeReviewDecision::Comment as i32,
                body: "Closed review".to_owned(),
            },
        )?)
        .await;
    assert_eq!(
        review.err().ok_or("closed review succeeded")?.code(),
        Code::FailedPrecondition
    );
    let merge = client
        .merge_change(authenticated(
            token,
            MergeChangeRequest {
                owner: "alice".to_owned(),
                repository: "project".to_owned(),
                number: 1,
                expected_revision_number: 1,
                idempotency_key: Uuid::new_v4().to_string(),
            },
        )?)
        .await;
    assert_eq!(
        merge.err().ok_or("closed merge succeeded")?.code(),
        Code::FailedPrecondition
    );
    Ok(())
}
