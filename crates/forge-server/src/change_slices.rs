use std::num::NonZeroU64;

use forge_core::{
    ActorHandle, ChangeSlice as CoreSlice, ChangeSliceKind as CoreKind, RepositoryName,
};
use forge_postgres::{SetChangeSlicesCommand, SetChangeSlicesError, set_change_slices};
use forge_protocol::v1::{
    ChangeSlice, ChangeSliceKind, SetChangeSlicesRequest, SetChangeSlicesResponse,
};
use tokio::sync::Mutex;
use tokio_postgres::Client;
use tonic::{Request, Response, Status};
use uuid::Uuid;

use crate::ControlAuthenticator;

pub(super) async fn set(
    authenticator: &ControlAuthenticator,
    auth_database: &Client,
    command_database: &Mutex<Client>,
    request: Request<SetChangeSlicesRequest>,
) -> Result<Response<SetChangeSlicesResponse>, Status> {
    let actor_id = authenticator.authenticate(&request, auth_database).await?;
    let request = request.into_inner();
    let key = request
        .idempotency_key
        .parse::<Uuid>()
        .map_err(|_| Status::invalid_argument("idempotency_key must be a UUID"))?;
    let owner = ActorHandle::new(request.owner)
        .map_err(|error| Status::invalid_argument(error.to_string()))?;
    let repository = RepositoryName::new(request.repository)
        .map_err(|error| Status::invalid_argument(error.to_string()))?;
    let parent_number = NonZeroU64::new(request.parent_number)
        .ok_or_else(|| Status::invalid_argument("parent number must be positive"))?;
    let slices = request
        .slices
        .into_iter()
        .map(parse)
        .collect::<Result<Vec<_>, _>>()?;
    let mut database = command_database.lock().await;
    let result = set_change_slices(
        &mut database,
        &SetChangeSlicesCommand {
            actor_id,
            idempotency_key: key,
            owner: &owner,
            repository: &repository,
            parent_number,
            slices: &slices,
        },
    )
    .await
    .map_err(|error| map_error(&error))?;
    drop(database);
    Ok(Response::new(SetChangeSlicesResponse {
        parent_number: result.parent_number().get(),
        slices: result.slices().iter().copied().map(message).collect(),
    }))
}

fn parse(message: ChangeSlice) -> Result<CoreSlice, Status> {
    let number = NonZeroU64::new(message.number)
        .ok_or_else(|| Status::invalid_argument("slice number must be positive"))?;
    let kind = match ChangeSliceKind::try_from(message.kind) {
        Ok(ChangeSliceKind::Required) => CoreKind::Required,
        Ok(ChangeSliceKind::Informational) => CoreKind::Informational,
        Ok(ChangeSliceKind::Unspecified) | Err(_) => {
            return Err(Status::invalid_argument(
                "slice kind must be required or informational",
            ));
        }
    };
    Ok(CoreSlice::new(number, kind))
}

pub(super) fn message(slice: CoreSlice) -> ChangeSlice {
    ChangeSlice {
        number: slice.number().get(),
        kind: match slice.kind() {
            CoreKind::Required => ChangeSliceKind::Required.into(),
            CoreKind::Informational => ChangeSliceKind::Informational.into(),
        },
    }
}

fn map_error(error: &SetChangeSlicesError) -> Status {
    match error {
        SetChangeSlicesError::PermissionDenied => Status::permission_denied(error.to_string()),
        SetChangeSlicesError::NotFound | SetChangeSlicesError::SliceNotFound => {
            Status::not_found(error.to_string())
        }
        SetChangeSlicesError::IdempotencyConflict
        | SetChangeSlicesError::ParentNotOpen
        | SetChangeSlicesError::SliceNotOpen
        | SetChangeSlicesError::AlreadyAssigned
        | SetChangeSlicesError::NestedSlice => Status::failed_precondition(error.to_string()),
        SetChangeSlicesError::DuplicateSlice
        | SetChangeSlicesError::SelfSlice
        | SetChangeSlicesError::TooManySlices
        | SetChangeSlicesError::InvalidNumber => Status::invalid_argument(error.to_string()),
        SetChangeSlicesError::InvalidStoredMetadata => {
            Status::data_loss("stored review-slice metadata is invalid")
        }
        SetChangeSlicesError::Database(_) => Status::internal("change slice update failed"),
    }
}
