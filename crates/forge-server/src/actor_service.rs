use std::{sync::Arc, time::Duration};

use forge_core::ActorHandle;
use forge_postgres::{ActorRecord, SetActorHandleError, set_hydra_actor_handle};
use forge_protocol::v1::{
    Actor, SetActorHandleRequest, SetActorHandleResponse,
    actor_service_server::{ActorService, ActorServiceServer},
};
use tokio::sync::{Mutex, Semaphore};
use tokio_postgres::Client;
use tonic::{Request, Response, Status};

use crate::ControlAuthenticator;

const MAX_REQUEST_BYTES: usize = 1_024;
const MAX_OPERATION_DURATION: Duration = Duration::from_secs(5);
const MAX_CONCURRENT_OPERATIONS: usize = 8;

pub(super) fn service(
    database: Arc<Mutex<Client>>,
    authenticator: ControlAuthenticator,
) -> ActorServiceServer<ActorApi> {
    ActorServiceServer::new(ActorApi {
        database,
        authenticator,
        request_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_OPERATIONS)),
    })
    .max_decoding_message_size(MAX_REQUEST_BYTES)
}

pub(super) struct ActorApi {
    database: Arc<Mutex<Client>>,
    authenticator: ControlAuthenticator,
    request_slots: Arc<Semaphore>,
}

#[tonic::async_trait]
impl ActorService for ActorApi {
    async fn set_handle(
        &self,
        request: Request<SetActorHandleRequest>,
    ) -> Result<Response<SetActorHandleResponse>, Status> {
        let _admission = self
            .request_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| Status::resource_exhausted("actor operations are at capacity"))?;
        let operation = async {
            let subject = self.authenticator.verify_human_subject(&request).await?;
            let handle = ActorHandle::new(request.into_inner().handle)
                .map_err(|error| Status::invalid_argument(error.to_string()))?;
            let mut database = self.database.lock().await;
            let actor = set_hydra_actor_handle(&mut database, &subject, &handle)
                .await
                .map_err(|error| map_set_handle_error(&error))?;
            drop(database);
            Ok::<_, Status>(SetActorHandleResponse {
                actor: Some(actor_message(&actor)),
            })
        };
        let response = tokio::time::timeout(MAX_OPERATION_DURATION, operation)
            .await
            .map_err(|_| Status::deadline_exceeded("actor handle update timed out"))??;
        Ok(Response::new(response))
    }
}

fn actor_message(actor: &ActorRecord) -> Actor {
    Actor {
        actor_id: actor.actor_id().to_string(),
        handle: actor.handle().as_str().to_owned(),
    }
}

fn map_set_handle_error(error: &SetActorHandleError) -> Status {
    match error {
        SetActorHandleError::HandleTaken => Status::already_exists(error.to_string()),
        SetActorHandleError::Database(_) => Status::internal("actor handle update failed"),
    }
}
