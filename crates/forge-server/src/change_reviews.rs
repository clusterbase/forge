use std::num::{NonZeroU32, NonZeroU64};

use forge_core::{
    ActorHandle, ChangeReviewBody, ChangeReviewDecision as CoreDecision, RepositoryName,
};
use forge_postgres::{
    ChangeReviewRecord, CreateChangeReviewCommand, CreateChangeReviewError, ListChangeReviewsError,
    ListChangeReviewsQuery, create_change_review, list_change_reviews,
};
use forge_protocol::v1::{
    ChangeReview, ChangeReviewDecision, CreateChangeReviewRequest, CreateChangeReviewResponse,
    ListChangeReviewsRequest, ListChangeReviewsResponse,
};
use tokio::sync::Mutex;
use tokio_postgres::Client;
use tonic::{Request, Response, Status};
use uuid::Uuid;

use crate::{ControlAuthenticator, page_token};

const DEFAULT_REVIEW_PAGE_SIZE: u32 = 25;
const MAX_REVIEW_PAGE_SIZE: u32 = 100;

pub(super) async fn create(
    authenticator: &ControlAuthenticator,
    auth_database: &Client,
    command_database: &Mutex<Client>,
    request: Request<CreateChangeReviewRequest>,
) -> Result<Response<CreateChangeReviewResponse>, Status> {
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
    let revision_number = NonZeroU64::new(command.revision_number)
        .ok_or_else(|| Status::invalid_argument("revision number must be positive"))?;
    let decision = parse_decision(command.decision)?;
    let body = if command.body.is_empty() {
        None
    } else {
        Some(
            ChangeReviewBody::new(command.body)
                .map_err(|error| Status::invalid_argument(error.to_string()))?,
        )
    };
    let mut database = command_database.lock().await;
    let review = create_change_review(
        &mut database,
        &CreateChangeReviewCommand {
            actor_id,
            idempotency_key: key,
            owner: &owner,
            repository: &repository,
            change_number,
            revision_number,
            decision,
            body: body.as_ref(),
        },
    )
    .await
    .map_err(|error| map_create_error(&error))?;
    drop(database);
    Ok(Response::new(CreateChangeReviewResponse {
        review: Some(review_message(&review)),
    }))
}

pub(super) async fn list(
    authenticator: &ControlAuthenticator,
    auth_database: &Client,
    request: Request<ListChangeReviewsRequest>,
) -> Result<Response<ListChangeReviewsResponse>, Status> {
    let actor_id = authenticator.authenticate(&request, auth_database).await?;
    let query = request.into_inner();
    let owner = ActorHandle::new(query.owner)
        .map_err(|error| Status::invalid_argument(error.to_string()))?;
    let repository = RepositoryName::new(query.repository)
        .map_err(|error| Status::invalid_argument(error.to_string()))?;
    let change_number = NonZeroU64::new(query.change_number)
        .ok_or_else(|| Status::invalid_argument("change number must be positive"))?;
    let page_size = page_size(query.page_size)?;
    let before = page_token::decode_sequence(&query.page_token)?;
    let page = list_change_reviews(
        auth_database,
        &ListChangeReviewsQuery {
            actor_id,
            owner: &owner,
            repository: &repository,
            change_number,
            before,
            page_size,
        },
    )
    .await
    .map_err(|error| map_list_error(&error))?;
    Ok(Response::new(ListChangeReviewsResponse {
        reviews: page.reviews().iter().map(review_message).collect(),
        next_page_token: page
            .next_before()
            .map(page_token::encode_sequence)
            .unwrap_or_default(),
        current_revision_number: page.current_revision_number().get(),
    }))
}

fn parse_decision(value: i32) -> Result<CoreDecision, Status> {
    match ChangeReviewDecision::try_from(value) {
        Ok(ChangeReviewDecision::Comment) => Ok(CoreDecision::Comment),
        Ok(ChangeReviewDecision::Approve) => Ok(CoreDecision::Approve),
        Ok(ChangeReviewDecision::RequestChanges) => Ok(CoreDecision::RequestChanges),
        Ok(ChangeReviewDecision::Unspecified) | Err(_) => {
            Err(Status::invalid_argument("review decision must be explicit"))
        }
    }
}

fn review_message(review: &ChangeReviewRecord) -> ChangeReview {
    ChangeReview {
        review_id: review.review_id().to_string(),
        change_id: review.change_id().to_string(),
        revision_number: review.revision_number().get(),
        reviewer: review.reviewer().as_str().to_owned(),
        decision: match review.decision() {
            CoreDecision::Comment => ChangeReviewDecision::Comment.into(),
            CoreDecision::Approve => ChangeReviewDecision::Approve.into(),
            CoreDecision::RequestChanges => ChangeReviewDecision::RequestChanges.into(),
        },
        body: review
            .body()
            .map_or_else(String::new, |body| body.as_str().to_owned()),
        is_current: review.is_current(),
        created_at_unix_seconds: review.created_at_unix_seconds(),
    }
}

fn page_size(requested: u32) -> Result<NonZeroU32, Status> {
    let selected = if requested == 0 {
        DEFAULT_REVIEW_PAGE_SIZE
    } else {
        requested
    };
    NonZeroU32::new(selected)
        .filter(|size| size.get() <= MAX_REVIEW_PAGE_SIZE)
        .ok_or_else(|| {
            Status::invalid_argument(format!(
                "page_size must be between 0 and {MAX_REVIEW_PAGE_SIZE}"
            ))
        })
}

fn map_create_error(error: &CreateChangeReviewError) -> Status {
    match error {
        CreateChangeReviewError::NotFound => Status::not_found(error.to_string()),
        CreateChangeReviewError::NotOpen
        | CreateChangeReviewError::StaleRevision
        | CreateChangeReviewError::SelfApproval
        | CreateChangeReviewError::IdempotencyConflict => {
            Status::failed_precondition(error.to_string())
        }
        CreateChangeReviewError::BodyRequired | CreateChangeReviewError::InvalidNumber => {
            Status::invalid_argument(error.to_string())
        }
        CreateChangeReviewError::InvalidStoredMetadata => {
            Status::data_loss("stored change review metadata is invalid")
        }
        CreateChangeReviewError::Database(_) => Status::internal("change review creation failed"),
    }
}

fn map_list_error(error: &ListChangeReviewsError) -> Status {
    match error {
        ListChangeReviewsError::NotFound => Status::not_found(error.to_string()),
        ListChangeReviewsError::InvalidNumber => Status::invalid_argument(error.to_string()),
        ListChangeReviewsError::InvalidStoredMetadata => {
            Status::data_loss("stored change review metadata is invalid")
        }
        ListChangeReviewsError::Database(_) => Status::internal("change review listing failed"),
    }
}
