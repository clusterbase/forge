use forge_core::{ActorHandle, RepositoryName};
use forge_postgres::{ReadRepositoryEventsError, RepositoryEventQuery, read_repository_events};
use forge_protocol::v1::{
    GetRepositoryEventCheckpointRequest, GetRepositoryEventCheckpointResponse,
};
use tokio_postgres::Client;
use tonic::{Request, Response, Status};

use super::{
    MAX_CONTROL_OPERATION_DURATION,
    repository_event_cursor::{RepositoryEventCursor, encode_repository_event_cursor},
};
use crate::ControlAuthenticator;

pub(super) async fn get(
    database: &Client,
    authenticator: &ControlAuthenticator,
    request: Request<GetRepositoryEventCheckpointRequest>,
    cursor_key: &[u8; 32],
) -> Result<Response<GetRepositoryEventCheckpointResponse>, Status> {
    let operation = async {
        let actor_id = authenticator.authenticate(&request, database).await?;
        let query = request.into_inner();
        let owner = ActorHandle::new(query.owner)
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        let repository = RepositoryName::new(query.name)
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        let batch = read_repository_events(
            database,
            actor_id,
            &owner,
            &repository,
            RepositoryEventQuery {
                after: 0,
                through: None,
                limit: std::num::NonZeroU32::MIN,
            },
        )
        .await
        .map_err(|error| map_error(&error))?;
        let cursor = RepositoryEventCursor::new(batch.high_water(), batch.high_water())
            .map_err(|_| Status::internal("repository event checkpoint is invalid"))?;
        encode_repository_event_cursor(cursor, batch.repository_id(), cursor_key)
            .map(|cursor| GetRepositoryEventCheckpointResponse { cursor })
            .map_err(|_| Status::internal("repository event cursor could not be encoded"))
    };
    tokio::time::timeout(MAX_CONTROL_OPERATION_DURATION, operation)
        .await
        .map_err(|_| Status::deadline_exceeded("repository event checkpoint timed out"))?
        .map(Response::new)
}

fn map_error(error: &ReadRepositoryEventsError) -> Status {
    match error {
        ReadRepositoryEventsError::PermissionDenied => {
            Status::not_found("repository was not found")
        }
        ReadRepositoryEventsError::InvalidCursor => {
            Status::data_loss("repository event checkpoint is invalid")
        }
        ReadRepositoryEventsError::LimitExceeded { .. } => {
            Status::internal("repository event batch bound is invalid")
        }
        ReadRepositoryEventsError::InvalidStoredMetadata => {
            Status::data_loss("stored repository event metadata is invalid")
        }
        ReadRepositoryEventsError::Database(_) => {
            Status::unavailable("repository event checkpoint could not be read")
        }
    }
}
