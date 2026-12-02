use super::*;

pub(super) async fn prove(
    client: &mut RepositoryServiceClient<tonic::transport::Channel>,
    issuer: &str,
    token: &str,
    repository_id: Uuid,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    prove_creation_rejections(client, issuer, token).await?;
    prove_access_rejections(client, issuer, token, repository_id).await
}

async fn prove_creation_rejections(
    client: &mut RepositoryServiceClient<tonic::transport::Channel>,
    issuer: &str,
    token: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let Err(conflict) = client
        .create_repository(request(token, "refs/heads/trunk")?)
        .await
    else {
        return Err("changed replay input was accepted".into());
    };
    assert_eq!(conflict.code(), Code::FailedPrecondition);
    let Err(unauthenticated) = client
        .create_repository(request("not-a-jwt", "refs/heads/main")?)
        .await
    else {
        return Err("invalid credential was accepted".into());
    };
    assert_eq!(unauthenticated.code(), Code::Unauthenticated);
    let unmapped_token = hydra_token_for(issuer, "unmapped-user", TEST_AUDIENCE)?;
    let Err(unmapped) = client
        .create_repository(request(&unmapped_token, "refs/heads/main")?)
        .await
    else {
        return Err("unmapped Hydra identity was accepted".into());
    };
    assert_eq!(unmapped.code(), Code::FailedPrecondition);
    assert_eq!(unmapped.message(), forge_protocol::HANDLE_REQUIRED);
    let wrong_audience = hydra_token_for(issuer, HYDRA_SUBJECT, "another-service")?;
    let Err(rejected_audience) = client
        .create_repository(request(&wrong_audience, "refs/heads/main")?)
        .await
    else {
        return Err("wrong Hydra audience was accepted".into());
    };
    assert_eq!(rejected_audience.code(), Code::Unauthenticated);
    let Err(invalid_default) = client
        .create_repository(request(token, "refs/tags/v1")?)
        .await
    else {
        return Err("non-branch default ref was accepted".into());
    };
    assert_eq!(invalid_default.code(), Code::InvalidArgument);
    let Err(reserved_suffix) = client
        .create_repository(create_request(
            token,
            Uuid::new_v4(),
            "project.git",
            "refs/heads/main",
        )?)
        .await
    else {
        return Err("a Git transport suffix was accepted as a repository name".into());
    };
    assert_eq!(reserved_suffix.code(), Code::InvalidArgument);
    Ok(())
}

async fn prove_access_rejections(
    client: &mut RepositoryServiceClient<tonic::transport::Channel>,
    issuer: &str,
    token: &str,
    repository_id: Uuid,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let missing = Uuid::new_v4();
    let Err(not_found) = client
        .get_publication_receipt(receipt_request(token, repository_id, missing)?)
        .await
    else {
        return Err("unknown receipt was returned".into());
    };
    assert_eq!(not_found.code(), Code::NotFound);
    let read_only_token = hydra_token_for(issuer, READ_ONLY_SUBJECT, TEST_AUDIENCE)?;
    let receipt = client
        .get_publication_receipt(receipt_request(
            &read_only_token,
            repository_id,
            RECEIPT_ID,
        )?)
        .await?
        .into_inner();
    assert_receipt(&receipt, repository_id);
    let unauthorized_token = hydra_token_for(issuer, UNAUTHORIZED_SUBJECT, TEST_AUDIENCE)?;
    prove_repository_discovery_rejections(client, token, &unauthorized_token).await?;
    let Err(credential_denied) = client
        .issue_git_credential(git_credential_request(&unauthorized_token)?)
        .await
    else {
        return Err("Git credential was issued without repository access".into());
    };
    assert_eq!(credential_denied.code(), Code::PermissionDenied);
    let Err(denied) = client
        .get_publication_receipt(receipt_request(
            &unauthorized_token,
            repository_id,
            RECEIPT_ID,
        )?)
        .await
    else {
        return Err("receipt was exposed without repository access".into());
    };
    assert_eq!(denied.code(), Code::PermissionDenied);
    prove_integrity_access(client, &read_only_token, &unauthorized_token, repository_id).await?;
    Ok(())
}
