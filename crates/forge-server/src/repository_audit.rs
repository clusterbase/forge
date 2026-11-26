use std::num::{NonZeroU32, NonZeroU64};

use forge_core::{ActorHandle, RepositoryName};
use forge_postgres::{
    ListRepositoryAuditError, RepositoryAuditEvent, list_repository_audit_events,
};
use forge_protocol::v1::{
    ListRepositoryAuditEventsRequest, ListRepositoryAuditEventsResponse,
    RepositoryAuditEvent as RepositoryAuditEventMessage,
};
use tokio_postgres::Client;
use tonic::{Request, Status};

use crate::{ControlAuthenticator, page_token};

const DEFAULT_PAGE_SIZE: u32 = 50;
const MAX_PAGE_SIZE: u32 = 100;

pub(crate) async fn list(
    database: &Client,
    authenticator: &ControlAuthenticator,
    request: Request<ListRepositoryAuditEventsRequest>,
) -> Result<ListRepositoryAuditEventsResponse, Status> {
    let actor_id = authenticator.authenticate(&request, database).await?;
    let query = request.into_inner();
    let owner = ActorHandle::new(query.owner)
        .map_err(|error| Status::invalid_argument(error.to_string()))?;
    let repository = RepositoryName::new(query.name)
        .map_err(|error| Status::invalid_argument(error.to_string()))?;
    let limit = page_size(query.page_size)?;
    let before = page_token::decode_sequence(&query.page_token)?.and_then(NonZeroU64::new);
    let page = list_repository_audit_events(database, actor_id, &owner, &repository, limit, before)
        .await
        .map_err(|error| map_error(&error))?;
    Ok(ListRepositoryAuditEventsResponse {
        events: page.events().iter().map(event_message).collect(),
        next_page_token: page
            .next_before()
            .map(|before| page_token::encode_sequence(before.get()))
            .unwrap_or_default(),
    })
}

fn page_size(requested: u32) -> Result<NonZeroU32, Status> {
    let requested = if requested == 0 {
        DEFAULT_PAGE_SIZE
    } else {
        requested
    };
    if requested > MAX_PAGE_SIZE {
        return Err(Status::invalid_argument(format!(
            "page_size exceeds maximum {MAX_PAGE_SIZE}"
        )));
    }
    NonZeroU32::new(requested).ok_or_else(|| Status::internal("audit page size is zero"))
}

pub(super) fn event_message(event: &RepositoryAuditEvent) -> RepositoryAuditEventMessage {
    RepositoryAuditEventMessage {
        sequence: event.sequence(),
        repository_id: event.repository_id().to_string(),
        actor_id: event.actor_id().to_string(),
        actor: event.actor().as_str().to_owned(),
        operation: event.operation().as_str().to_owned(),
        outcome: event.outcome().as_str().to_owned(),
        target: event.target().to_owned(),
        reason: event.reason().map(str::to_owned),
        idempotency_key: event.idempotency_key().map(|key| key.to_string()),
        created_at_unix_seconds: event.created_at_unix_seconds(),
    }
}

fn map_error(error: &ListRepositoryAuditError) -> Status {
    match error {
        ListRepositoryAuditError::PermissionDenied => Status::not_found("repository was not found"),
        ListRepositoryAuditError::InvalidCursor => {
            Status::invalid_argument("page_token is invalid")
        }
        ListRepositoryAuditError::InvalidStoredMetadata => {
            Status::data_loss("stored repository audit metadata is invalid")
        }
        ListRepositoryAuditError::Database(_) => {
            Status::unavailable("repository audit history could not be read")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::page_size;

    #[test]
    fn audit_page_size_is_bounded() -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(page_size(0)?.get(), 50);
        assert_eq!(page_size(100)?.get(), 100);
        assert!(page_size(101).is_err());
        Ok(())
    }
}
