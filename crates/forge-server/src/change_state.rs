use crate::ControlAuthenticator;
use forge_core::{ActorHandle, ChangeState as CoreChangeState, RepositoryName};
use forge_postgres::{SetChangeStateCommand, SetChangeStateError, set_change_state};
use forge_protocol::v1::{ChangeState, SetChangeStateRequest, SetChangeStateResponse};
use std::{num::NonZeroU64, sync::Arc};
use tokio::sync::Mutex;
use tokio_postgres::Client;
use tonic::{Request, Response, Status};
use uuid::Uuid;

pub(super) async fn set(
    authenticator: &ControlAuthenticator,
    auth_database: &Client,
    command_database: &Arc<Mutex<Client>>,
    request: Request<SetChangeStateRequest>,
) -> Result<Response<SetChangeStateResponse>, Status> {
    let actor_id = authenticator.authenticate(&request, auth_database).await?;
    let command = request.into_inner();
    let key = command
        .idempotency_key
        .parse::<Uuid>()
        .map_err(|_| Status::invalid_argument("idempotency_key must be a UUID"))?;
    let owner = ActorHandle::new(command.owner)
        .map_err(|error| Status::invalid_argument(error.to_string()))?;
    let repository = RepositoryName::new(command.repository)
        .map_err(|error| Status::invalid_argument(error.to_string()))?;
    let change_number = NonZeroU64::new(command.change_number)
        .ok_or_else(|| Status::invalid_argument("change number must be positive"))?;
    let state = match ChangeState::try_from(command.state) {
        Ok(ChangeState::Open) => CoreChangeState::Open,
        Ok(ChangeState::Closed) => CoreChangeState::Closed,
        Ok(ChangeState::Unspecified | ChangeState::Landed) | Err(_) => {
            return Err(Status::invalid_argument("state must be open or closed"));
        }
    };
    let mut database = command_database.lock().await;
    let result = set_change_state(
        &mut database,
        &SetChangeStateCommand {
            actor_id,
            idempotency_key: key,
            owner: &owner,
            repository: &repository,
            change_number,
            state,
        },
    )
    .await
    .map_err(|error| map_set_state_error(&error))?;
    drop(database);
    Ok(Response::new(SetChangeStateResponse {
        change_number: result.change_number,
        state: match result.state {
            CoreChangeState::Open => ChangeState::Open as i32,
            CoreChangeState::Closed => ChangeState::Closed as i32,
            CoreChangeState::Landed => ChangeState::Landed as i32,
        },
    }))
}

fn map_set_state_error(error: &SetChangeStateError) -> Status {
    match error {
        SetChangeStateError::NotFound => Status::not_found(error.to_string()),
        SetChangeStateError::InvalidNumber | SetChangeStateError::InvalidState => {
            Status::invalid_argument(error.to_string())
        }
        SetChangeStateError::IdempotencyConflict
        | SetChangeStateError::Landed
        | SetChangeStateError::MissingRefs => Status::failed_precondition(error.to_string()),
        SetChangeStateError::InvalidStoredMetadata | SetChangeStateError::Database(_) => {
            Status::internal("change state transition failed")
        }
    }
}
