use std::{
    num::{NonZeroU32, NonZeroU64},
    sync::Arc,
    time::Duration,
};

use forge_core::{
    ActorHandle, CollaborationContent, IssueCommentBody, IssueState as CoreIssueState,
    RepositoryName,
};
use forge_postgres::{
    CreateIssueCommentCommand, CreateIssueCommentError, CreateIssueError, FindIssueError,
    IssueCommentRecord, IssueRecord, IssueSummaryRecord, ListIssueCommentsError,
    ListIssueCommentsQuery, ListIssuesError, SetIssueStateCommand, SetIssueStateError,
    create_issue, create_issue_comment, find_issue, list_issue_comments, list_issues,
    set_issue_state,
};
use forge_protocol::v1::{
    CreateIssueCommentRequest, CreateIssueCommentResponse, CreateIssueRequest, CreateIssueResponse,
    GetIssueRequest, GetIssueResponse, Issue, IssueComment, IssueState as ProtocolIssueState,
    IssueStateFilter, IssueSummary, ListIssueCommentsRequest, ListIssueCommentsResponse,
    ListIssuesRequest, ListIssuesResponse, SetIssueStateRequest, SetIssueStateResponse,
    issue_service_server::{IssueService, IssueServiceServer},
};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};
use tokio_postgres::Client;
use tonic::{Request, Response, Status};
use uuid::Uuid;

use crate::{ControlAuthenticator, page_token};

const MAX_REQUEST_BYTES: usize = 72 * 1_024;
const MAX_OPERATION_DURATION: Duration = Duration::from_secs(5);
const MAX_CONCURRENT_OPERATIONS: usize = 8;
const MAX_ISSUE_LIST_LIMIT: u32 = 100;
const DEFAULT_COMMENT_PAGE_SIZE: u32 = 25;
const MAX_COMMENT_PAGE_SIZE: u32 = 100;

pub(super) fn service(
    auth_database: Arc<Client>,
    command_database: Arc<Mutex<Client>>,
    authenticator: ControlAuthenticator,
) -> IssueServiceServer<IssueApi> {
    IssueServiceServer::new(IssueApi {
        auth_database,
        command_database,
        authenticator,
        request_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_OPERATIONS)),
    })
    .max_decoding_message_size(MAX_REQUEST_BYTES)
}

pub(super) struct IssueApi {
    auth_database: Arc<Client>,
    command_database: Arc<Mutex<Client>>,
    authenticator: ControlAuthenticator,
    request_slots: Arc<Semaphore>,
}

#[tonic::async_trait]
impl IssueService for IssueApi {
    async fn set_issue_state(
        &self,
        request: Request<SetIssueStateRequest>,
    ) -> Result<Response<SetIssueStateResponse>, Status> {
        let _admission = admit(&self.request_slots)?;
        let operation = async {
            let actor_id = self
                .authenticator
                .authenticate(&request, &self.auth_database)
                .await?;
            let command = request.into_inner();
            let key = command
                .idempotency_key
                .parse::<Uuid>()
                .map_err(|_| Status::invalid_argument("idempotency_key must be a UUID"))?;
            let owner = ActorHandle::new(command.owner)
                .map_err(|error| Status::invalid_argument(error.to_string()))?;
            let repository = RepositoryName::new(command.repository)
                .map_err(|error| Status::invalid_argument(error.to_string()))?;
            let issue_number = NonZeroU64::new(command.issue_number)
                .ok_or_else(|| Status::invalid_argument("issue number must be positive"))?;
            let state = match ProtocolIssueState::try_from(command.state) {
                Ok(ProtocolIssueState::Open) => CoreIssueState::Open,
                Ok(ProtocolIssueState::Closed) => CoreIssueState::Closed,
                Ok(ProtocolIssueState::Unspecified) | Err(_) => {
                    return Err(Status::invalid_argument("state must be open or closed"));
                }
            };
            let mut database = self.command_database.lock().await;
            let result = set_issue_state(
                &mut database,
                &SetIssueStateCommand {
                    actor_id,
                    idempotency_key: key,
                    owner: &owner,
                    repository: &repository,
                    issue_number,
                    state,
                },
            )
            .await
            .map_err(|error| map_set_state_error(&error))?;
            drop(database);
            Ok::<_, Status>(SetIssueStateResponse {
                issue_number: result.issue_number(),
                state: issue_state_message(result.state()),
            })
        };
        let response = tokio::time::timeout(MAX_OPERATION_DURATION, operation)
            .await
            .map_err(|_| Status::deadline_exceeded("issue state transition timed out"))??;
        Ok(Response::new(response))
    }

    async fn create_issue_comment(
        &self,
        request: Request<CreateIssueCommentRequest>,
    ) -> Result<Response<CreateIssueCommentResponse>, Status> {
        let _admission = admit(&self.request_slots)?;
        let operation = async {
            let actor_id = self
                .authenticator
                .authenticate(&request, &self.auth_database)
                .await?;
            let command = request.into_inner();
            let key = command
                .idempotency_key
                .parse::<Uuid>()
                .map_err(|_| Status::invalid_argument("idempotency_key must be a UUID"))?;
            let owner = ActorHandle::new(command.owner)
                .map_err(|error| Status::invalid_argument(error.to_string()))?;
            let repository = RepositoryName::new(command.repository)
                .map_err(|error| Status::invalid_argument(error.to_string()))?;
            let issue_number = NonZeroU64::new(command.issue_number)
                .ok_or_else(|| Status::invalid_argument("issue number must be positive"))?;
            let body = IssueCommentBody::new(command.body)
                .map_err(|error| Status::invalid_argument(error.to_string()))?;
            let mut database = self.command_database.lock().await;
            let comment = create_issue_comment(
                &mut database,
                &CreateIssueCommentCommand {
                    actor_id,
                    idempotency_key: key,
                    owner: &owner,
                    repository: &repository,
                    issue_number,
                    body: &body,
                },
            )
            .await
            .map_err(|error| map_create_comment_error(&error))?;
            drop(database);
            Ok::<_, Status>(CreateIssueCommentResponse {
                comment: Some(issue_comment_message(&comment)),
            })
        };
        let response = tokio::time::timeout(MAX_OPERATION_DURATION, operation)
            .await
            .map_err(|_| Status::deadline_exceeded("issue comment creation timed out"))??;
        Ok(Response::new(response))
    }

    async fn list_issue_comments(
        &self,
        request: Request<ListIssueCommentsRequest>,
    ) -> Result<Response<ListIssueCommentsResponse>, Status> {
        let _admission = admit(&self.request_slots)?;
        let operation = async {
            let actor_id = self
                .authenticator
                .authenticate(&request, &self.auth_database)
                .await?;
            let query = request.into_inner();
            let owner = ActorHandle::new(query.owner)
                .map_err(|error| Status::invalid_argument(error.to_string()))?;
            let repository = RepositoryName::new(query.repository)
                .map_err(|error| Status::invalid_argument(error.to_string()))?;
            let issue_number = NonZeroU64::new(query.issue_number)
                .ok_or_else(|| Status::invalid_argument("issue number must be positive"))?;
            let page_size = comment_page_size(query.page_size)?;
            let after = page_token::decode_sequence(&query.page_token)?;
            let page = list_issue_comments(
                &self.auth_database,
                &ListIssueCommentsQuery {
                    actor_id,
                    owner: &owner,
                    repository: &repository,
                    issue_number,
                    after,
                    page_size,
                },
            )
            .await
            .map_err(|error| map_list_comments_error(&error))?;
            Ok::<_, Status>(ListIssueCommentsResponse {
                comments: page.comments().iter().map(issue_comment_message).collect(),
                next_page_token: page
                    .next_after()
                    .map(page_token::encode_sequence)
                    .unwrap_or_default(),
            })
        };
        let response = tokio::time::timeout(MAX_OPERATION_DURATION, operation)
            .await
            .map_err(|_| Status::deadline_exceeded("issue comment listing timed out"))??;
        Ok(Response::new(response))
    }

    async fn create_issue(
        &self,
        request: Request<CreateIssueRequest>,
    ) -> Result<Response<CreateIssueResponse>, Status> {
        let _admission = admit(&self.request_slots)?;
        let operation = async {
            let actor_id = self
                .authenticator
                .authenticate(&request, &self.auth_database)
                .await?;
            let command = request.into_inner();
            let key = command
                .idempotency_key
                .parse::<Uuid>()
                .map_err(|_| Status::invalid_argument("idempotency_key must be a UUID"))?;
            let owner = ActorHandle::new(command.owner)
                .map_err(|error| Status::invalid_argument(error.to_string()))?;
            let repository = RepositoryName::new(command.repository)
                .map_err(|error| Status::invalid_argument(error.to_string()))?;
            let content = CollaborationContent::issue(command.title, command.body)
                .map_err(|error| Status::invalid_argument(error.to_string()))?;
            let mut database = self.command_database.lock().await;
            let issue = create_issue(&mut database, actor_id, key, &owner, &repository, &content)
                .await
                .map_err(|error| map_create_error(&error))?;
            drop(database);
            Ok::<_, Status>(CreateIssueResponse {
                issue: Some(issue_message(&issue)),
            })
        };
        let response = tokio::time::timeout(MAX_OPERATION_DURATION, operation)
            .await
            .map_err(|_| Status::deadline_exceeded("issue creation timed out"))??;
        Ok(Response::new(response))
    }

    async fn list_issues(
        &self,
        request: Request<ListIssuesRequest>,
    ) -> Result<Response<ListIssuesResponse>, Status> {
        let _admission = admit(&self.request_slots)?;
        let operation = async {
            let actor_id = self
                .authenticator
                .authenticate(&request, &self.auth_database)
                .await?;
            let query = request.into_inner();
            let owner = ActorHandle::new(query.owner)
                .map_err(|error| Status::invalid_argument(error.to_string()))?;
            let repository = RepositoryName::new(query.repository)
                .map_err(|error| Status::invalid_argument(error.to_string()))?;
            let limit = NonZeroU32::new(query.limit)
                .filter(|limit| limit.get() <= MAX_ISSUE_LIST_LIMIT)
                .ok_or_else(|| {
                    Status::invalid_argument(format!(
                        "limit must be between 1 and {MAX_ISSUE_LIST_LIMIT}"
                    ))
                })?;
            let state = match IssueStateFilter::try_from(query.state) {
                Ok(IssueStateFilter::All) => None,
                Ok(IssueStateFilter::Open) => Some(CoreIssueState::Open),
                Ok(IssueStateFilter::Closed) => Some(CoreIssueState::Closed),
                Err(_) => return Err(Status::invalid_argument("state filter is invalid")),
            };
            let issues = list_issues(
                &self.auth_database,
                actor_id,
                &owner,
                &repository,
                limit,
                state,
            )
            .await
            .map_err(|error| map_list_error(&error))?;
            Ok::<_, Status>(ListIssuesResponse {
                issues: issues.iter().map(issue_summary_message).collect(),
            })
        };
        let response = tokio::time::timeout(MAX_OPERATION_DURATION, operation)
            .await
            .map_err(|_| Status::deadline_exceeded("issue listing timed out"))??;
        Ok(Response::new(response))
    }

    async fn get_issue(
        &self,
        request: Request<GetIssueRequest>,
    ) -> Result<Response<GetIssueResponse>, Status> {
        let _admission = admit(&self.request_slots)?;
        let operation = async {
            let actor_id = self
                .authenticator
                .authenticate(&request, &self.auth_database)
                .await?;
            let query = request.into_inner();
            let owner = ActorHandle::new(query.owner)
                .map_err(|error| Status::invalid_argument(error.to_string()))?;
            let repository = RepositoryName::new(query.repository)
                .map_err(|error| Status::invalid_argument(error.to_string()))?;
            let number = NonZeroU64::new(query.number)
                .ok_or_else(|| Status::invalid_argument("issue number must be positive"))?;
            let issue = find_issue(&self.auth_database, actor_id, &owner, &repository, number)
                .await
                .map_err(|error| map_find_error(&error))?;
            Ok::<_, Status>(GetIssueResponse {
                issue: Some(issue_message(&issue)),
            })
        };
        let response = tokio::time::timeout(MAX_OPERATION_DURATION, operation)
            .await
            .map_err(|_| Status::deadline_exceeded("issue lookup timed out"))??;
        Ok(Response::new(response))
    }
}

fn issue_message(issue: &IssueRecord) -> Issue {
    Issue {
        issue_id: issue.issue_id().to_string(),
        repository_id: issue.repository_id().to_string(),
        number: issue.number(),
        author: issue.author().as_str().to_owned(),
        title: issue.content().title().to_owned(),
        body: issue.content().body().to_owned(),
        created_at_unix_seconds: issue.created_at_unix_seconds(),
        state: issue_state_message(issue.state()),
    }
}

fn issue_summary_message(issue: &IssueSummaryRecord) -> IssueSummary {
    IssueSummary {
        issue_id: issue.issue_id().to_string(),
        repository_id: issue.repository_id().to_string(),
        number: issue.number(),
        author: issue.author().as_str().to_owned(),
        title: issue.title().to_owned(),
        created_at_unix_seconds: issue.created_at_unix_seconds(),
        state: issue_state_message(issue.state()),
    }
}

const fn issue_state_message(state: CoreIssueState) -> i32 {
    match state {
        CoreIssueState::Open => ProtocolIssueState::Open as i32,
        CoreIssueState::Closed => ProtocolIssueState::Closed as i32,
    }
}

fn issue_comment_message(comment: &IssueCommentRecord) -> IssueComment {
    IssueComment {
        comment_id: comment.comment_id().to_string(),
        issue_id: comment.issue_id().to_string(),
        author: comment.author().as_str().to_owned(),
        body: comment.body().as_str().to_owned(),
        created_at_unix_seconds: comment.created_at_unix_seconds(),
    }
}

fn comment_page_size(requested: u32) -> Result<NonZeroU32, Status> {
    let selected = if requested == 0 {
        DEFAULT_COMMENT_PAGE_SIZE
    } else {
        requested
    };
    NonZeroU32::new(selected)
        .filter(|size| size.get() <= MAX_COMMENT_PAGE_SIZE)
        .ok_or_else(|| {
            Status::invalid_argument(format!(
                "page_size must be between 0 and {MAX_COMMENT_PAGE_SIZE}"
            ))
        })
}

fn admit(slots: &Arc<Semaphore>) -> Result<OwnedSemaphorePermit, Status> {
    Arc::clone(slots)
        .try_acquire_owned()
        .map_err(|_| Status::resource_exhausted("issue operation capacity is exhausted"))
}

fn map_create_error(error: &CreateIssueError) -> Status {
    match error {
        CreateIssueError::PermissionDenied => Status::permission_denied(error.to_string()),
        CreateIssueError::IdempotencyConflict => Status::failed_precondition(error.to_string()),
        CreateIssueError::InvalidStoredMetadata => {
            Status::data_loss("stored issue metadata is invalid")
        }
        CreateIssueError::Database(_) => Status::internal("issue creation failed"),
    }
}

fn map_list_error(error: &ListIssuesError) -> Status {
    match error {
        ListIssuesError::PermissionDenied => Status::permission_denied(error.to_string()),
        ListIssuesError::InvalidStoredMetadata => {
            Status::data_loss("stored issue metadata is invalid")
        }
        ListIssuesError::Database(_) => Status::internal("issue listing failed"),
    }
}

fn map_set_state_error(error: &SetIssueStateError) -> Status {
    match error {
        SetIssueStateError::NotFound => Status::not_found(error.to_string()),
        SetIssueStateError::InvalidNumber => Status::invalid_argument(error.to_string()),
        SetIssueStateError::IdempotencyConflict => Status::failed_precondition(error.to_string()),
        SetIssueStateError::InvalidStoredMetadata => {
            Status::data_loss("stored issue state metadata is invalid")
        }
        SetIssueStateError::Database(_) => Status::internal("issue state transition failed"),
    }
}

fn map_find_error(error: &FindIssueError) -> Status {
    match error {
        FindIssueError::NotFound => Status::not_found(error.to_string()),
        FindIssueError::InvalidNumber => Status::invalid_argument(error.to_string()),
        FindIssueError::InvalidStoredMetadata => {
            Status::data_loss("stored issue metadata is invalid")
        }
        FindIssueError::Database(_) => Status::internal("issue lookup failed"),
    }
}

fn map_create_comment_error(error: &CreateIssueCommentError) -> Status {
    match error {
        CreateIssueCommentError::NotFound => Status::not_found(error.to_string()),
        CreateIssueCommentError::InvalidNumber => Status::invalid_argument(error.to_string()),
        CreateIssueCommentError::IdempotencyConflict => {
            Status::failed_precondition(error.to_string())
        }
        CreateIssueCommentError::InvalidStoredMetadata => {
            Status::data_loss("stored issue comment metadata is invalid")
        }
        CreateIssueCommentError::Database(_) => Status::internal("issue comment creation failed"),
    }
}

fn map_list_comments_error(error: &ListIssueCommentsError) -> Status {
    match error {
        ListIssueCommentsError::NotFound => Status::not_found(error.to_string()),
        ListIssueCommentsError::InvalidNumber => Status::invalid_argument(error.to_string()),
        ListIssueCommentsError::InvalidStoredMetadata => {
            Status::data_loss("stored issue comment metadata is invalid")
        }
        ListIssueCommentsError::Database(_) => Status::internal("issue comment listing failed"),
    }
}
