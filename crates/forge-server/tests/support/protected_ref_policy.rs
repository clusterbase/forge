use std::{error::Error, net::SocketAddr, time::Duration};

use forge_protocol::v1::{
    ListBranchesRequest, ProtectedRefPolicy, SetProtectedRefRequest, SetProtectedRefResponse,
    repository_service_client::RepositoryServiceClient,
};
use prost::Message;
use tonic::{Code, Request, metadata::MetadataValue, transport::Channel};
use uuid::Uuid;

use super::grpc_web_support::grpc_web_unary;

pub(super) async fn prove(
    client: &mut RepositoryServiceClient<Channel>,
    address: SocketAddr,
    token: &str,
    collaborator_token: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let key = Uuid::new_v4();
    let protected = client
        .set_protected_ref(request(token, key, "refs/heads/main", Some(2))?)
        .await?
        .into_inner();
    assert_eq!(
        protected.policy,
        Some(ProtectedRefPolicy {
            ref_name: "refs/heads/main".to_owned(),
            required_approvals: 2,
        })
    );
    let replayed = client
        .set_protected_ref(request(token, key, "refs/heads/main", Some(2))?)
        .await?
        .into_inner();
    assert_eq!(replayed, protected);
    assert_branch_policy(client, token, Some(2)).await?;
    prove_rejections(client, token, collaborator_token, key).await?;

    let removed = grpc_web(address, token, Uuid::new_v4(), "refs/heads/main", None).await?;
    assert!(removed.policy.is_none());
    assert_branch_policy(client, token, None).await?;
    Ok(())
}

async fn prove_rejections(
    client: &mut RepositoryServiceClient<Channel>,
    token: &str,
    collaborator_token: &str,
    used_key: Uuid,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let Err(conflict) = client
        .set_protected_ref(request(token, used_key, "refs/heads/main", Some(3))?)
        .await
    else {
        return Err("changed protected-ref replay was accepted".into());
    };
    assert_eq!(conflict.code(), Code::FailedPrecondition);
    for required_approvals in [Some(1), None] {
        let Err(collaborator) = client
            .set_protected_ref(request(
                collaborator_token,
                Uuid::new_v4(),
                "refs/heads/main",
                required_approvals,
            )?)
            .await
        else {
            return Err("non-owner write collaborator changed protected refs".into());
        };
        assert_eq!(collaborator.code(), Code::PermissionDenied);
    }
    let Err(missing) = client
        .set_protected_ref(request(
            token,
            Uuid::new_v4(),
            "refs/heads/missing",
            Some(1),
        )?)
        .await
    else {
        return Err("missing branch was protected".into());
    };
    assert_eq!(missing.code(), Code::NotFound);
    let Err(non_default) = client
        .set_protected_ref(request(
            token,
            Uuid::new_v4(),
            "refs/heads/feature/zeta",
            Some(1),
        )?)
        .await
    else {
        return Err("non-default branch was protected without a landing path".into());
    };
    assert_eq!(non_default.code(), Code::InvalidArgument);
    Ok(())
}

async fn assert_branch_policy(
    client: &mut RepositoryServiceClient<Channel>,
    token: &str,
    required_approvals: Option<u32>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut request = Request::new(ListBranchesRequest {
        owner: "creator".to_owned(),
        name: "project".to_owned(),
        page_size: 25,
        page_token: String::new(),
    });
    authorize(&mut request, token)?;
    let branches = client.list_branches(request).await?.into_inner().branches;
    let main = branches
        .iter()
        .find(|branch| branch.ref_name == "refs/heads/main")
        .ok_or("main branch was not listed")?;
    assert_eq!(main.required_approvals, required_approvals);
    Ok(())
}

fn request(
    token: &str,
    key: Uuid,
    ref_name: &str,
    required_approvals: Option<u32>,
) -> Result<Request<SetProtectedRefRequest>, Box<dyn Error + Send + Sync>> {
    let mut request = Request::new(SetProtectedRefRequest {
        idempotency_key: key.to_string(),
        owner: "creator".to_owned(),
        name: "project".to_owned(),
        ref_name: ref_name.to_owned(),
        required_approvals,
    });
    request.set_timeout(Duration::from_secs(5));
    authorize(&mut request, token)?;
    Ok(request)
}

async fn grpc_web(
    address: SocketAddr,
    token: &str,
    key: Uuid,
    ref_name: &str,
    required_approvals: Option<u32>,
) -> Result<SetProtectedRefResponse, Box<dyn Error + Send + Sync>> {
    let message = SetProtectedRefRequest {
        idempotency_key: key.to_string(),
        owner: "creator".to_owned(),
        name: "project".to_owned(),
        ref_name: ref_name.to_owned(),
        required_approvals,
    }
    .encode_to_vec();
    grpc_web_unary(
        address,
        "forge.v1.RepositoryService",
        "SetProtectedRef",
        token,
        message,
    )
    .await
}

fn authorize<T>(request: &mut Request<T>, token: &str) -> Result<(), Box<dyn Error + Send + Sync>> {
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    Ok(())
}
