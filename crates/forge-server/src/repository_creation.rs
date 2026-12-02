use super::{
    CreateRepositoryError, CreateRepositoryRequest, CreateRepositoryResponse, GitRefName,
    MAX_CONTROL_OPERATION_DURATION, RepositoryApi, RepositoryName, Request, Response, Status, Uuid,
    try_admit,
};

pub(super) async fn create<S: Send + Sync>(
    api: &RepositoryApi<S>,
    request: Request<CreateRepositoryRequest>,
) -> Result<Response<CreateRepositoryResponse>, Status> {
    let _admission = try_admit(&api.request_slots)?;
    let operation = async {
        let (subject, organization, _) = api.authenticator.repository_identity(&request).await?;
        if let Some(org) = organization {
            api.authenticator
                .membership
                .as_ref()
                .ok_or_else(crate::organization_access::unavailable)?
                .check(&subject, org, Some(org))
                .await?;
        }
        let command = request.into_inner();
        let idempotency_key = command
            .idempotency_key
            .parse::<Uuid>()
            .map_err(|_| Status::invalid_argument("idempotency_key must be a UUID"))?;
        let default_ref_name = GitRefName::new(command.default_ref_name)
            .map_err(|_| Status::invalid_argument("default_ref_name is invalid"))?;
        if !default_ref_name.as_str().starts_with("refs/heads/") {
            return Err(map_creation_error(
                &CreateRepositoryError::InvalidDefaultRef,
            ));
        }
        let name = RepositoryName::new(command.name)
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        let mut database = api.command_database.lock().await;
        let actor_id = forge_postgres::ensure_publish_actor(&mut database, &subject)
            .await
            .map_err(|_| Status::internal("Forge account provisioning failed"))?;
        let owner = if let Some(org) = organization {
            forge_postgres::ensure_organization_namespace(&mut database, org)
                .await
                .map_err(|_| Status::internal("organization namespace provisioning failed"))?
        } else {
            actor_id
        };
        let result = forge_postgres::create_owned_repository(
            &mut database,
            actor_id,
            owner,
            idempotency_key,
            &name,
            &default_ref_name,
        )
        .await;
        drop(database);
        result.map_err(|error| map_creation_error(&error))
    };
    let created = tokio::time::timeout(MAX_CONTROL_OPERATION_DURATION, operation)
        .await
        .map_err(|_| Status::deadline_exceeded("repository creation timed out"))??;

    Ok(Response::new(CreateRepositoryResponse {
        repository_id: created.repository_id().to_string(),
        default_ref_name: created.default_ref_name().as_str().to_owned(),
        owner: created.owner().as_str().to_owned(),
        name: created.name().as_str().to_owned(),
    }))
}

fn map_creation_error(error: &CreateRepositoryError) -> Status {
    match error {
        CreateRepositoryError::IdempotencyConflict => {
            Status::failed_precondition(error.to_string())
        }
        CreateRepositoryError::NameConflict => Status::already_exists(error.to_string()),
        CreateRepositoryError::InvalidDefaultRef => Status::invalid_argument(error.to_string()),
        CreateRepositoryError::InvalidOwner(_) | CreateRepositoryError::Database(_) => {
            Status::internal("repository creation failed")
        }
    }
}
