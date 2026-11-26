use std::{
    num::{NonZeroU16, NonZeroU32},
    sync::Arc,
    time::Duration,
};

use crate::{
    ControlAuthenticator, ObjectReadError, ObjectReader,
    git_fetch::FetchGraphError,
    repository_integrity::{IntegrityMode, RepositoryIntegrityError, check_repository},
    storage::ImmutableStore,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use forge_core::{ActorHandle, GitRefName, RepositoryName, RepositoryPermission};
use forge_objects::ObjectStoreError;
use forge_postgres::{
    AccessibleRepository, CreateRepositoryError, ObjectLookupError, PublicationReceiptError,
    RepositoryListCursor, RepositoryListingError, RepositoryRefError, SetProtectedRefCommand,
    SetProtectedRefError, authorize_actor_repository, create_repository,
    find_accessible_repository, find_publication_receipt, find_repository_by_owner_name,
    issue_git_credential, list_accessible_published_branches, list_accessible_repositories,
    set_protected_ref,
};
use forge_protocol::v1::{
    Branch, CheckRepositoryRequest, CheckRepositoryResponse, CreateRepositoryRequest,
    CreateRepositoryResponse, GetPublicationReceiptRequest, GetPublicationReceiptResponse,
    GetRepositoryEventCheckpointRequest, GetRepositoryEventCheckpointResponse,
    GetRepositoryRequest, GetRepositoryResponse, IssueGitCredentialRequest,
    IssueGitCredentialResponse, ListBranchesRequest, ListBranchesResponse, ListRepositoriesRequest,
    ListRepositoriesResponse, ListRepositoryAuditEventsRequest, ListRepositoryAuditEventsResponse,
    ProtectedRefPolicy as ProtectedRefPolicyMessage, PublicationRefResult,
    Repository as RepositoryMessage, RepositoryDefaultHead as RepositoryDefaultHeadMessage,
    RepositoryPermission as RepositoryPermissionMessage, SetProtectedRefRequest,
    SetProtectedRefResponse, WatchRepositoryEventsRequest,
    repository_service_server::{RepositoryService, RepositoryServiceServer},
};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};
use tokio_postgres::Client;
use tonic::{Request, Response, Status};
use uuid::Uuid;

#[path = "repository_event_checkpoint.rs"]
mod repository_event_checkpoint;
#[path = "repository_event_cursor.rs"]
mod repository_event_cursor;
#[path = "repository_event_stream.rs"]
mod repository_event_stream;

const MAX_CONTROL_REQUEST_BYTES: usize = 4 * 1_024;
const MAX_CONTROL_RESPONSE_BYTES: usize = 512 * 1_024;
const MAX_CONTROL_OPERATION_DURATION: Duration = Duration::from_secs(5);
const MAX_CONCURRENT_REPOSITORY_COMMANDS: usize = 8;
const MAX_CONCURRENT_INTEGRITY_CHECKS: usize = 2;
const MAX_INTEGRITY_OPERATION_DURATION: Duration = Duration::from_secs(30);
const GIT_CREDENTIAL_RANDOM_BYTES: usize = 32;
const DEFAULT_REPOSITORY_PAGE_SIZE: u32 = 25;
const MAX_REPOSITORY_PAGE_SIZE: u32 = 100;
const MAX_REPOSITORY_PAGE_TOKEN_BYTES: usize = 768;
const MAX_BRANCH_PAGE_TOKEN_BYTES: usize = 2 * 1_024;

pub(super) fn service<S>(
    auth_database: Arc<Client>,
    command_database: Arc<Mutex<Client>>,
    authority: Arc<S>,
    object_reader: Arc<ObjectReader>,
    authenticator: ControlAuthenticator,
    events: crate::repository_event_wakeup::RepositoryEventDependencies,
) -> RepositoryServiceServer<RepositoryApi<S>>
where
    S: ImmutableStore + Send + Sync + 'static,
{
    let event_stream_slots = Arc::clone(&events.stream_slots);
    RepositoryServiceServer::new(RepositoryApi {
        auth_database,
        command_database,
        authority,
        object_reader,
        authenticator,
        events,
        request_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_REPOSITORY_COMMANDS)),
        event_stream_slots,
        integrity_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_INTEGRITY_CHECKS)),
    })
    .max_decoding_message_size(MAX_CONTROL_REQUEST_BYTES)
    .max_encoding_message_size(MAX_CONTROL_RESPONSE_BYTES)
}

pub(super) struct RepositoryApi<S> {
    auth_database: Arc<Client>,
    command_database: Arc<Mutex<Client>>,
    authority: Arc<S>,
    object_reader: Arc<ObjectReader>,
    authenticator: ControlAuthenticator,
    events: crate::repository_event_wakeup::RepositoryEventDependencies,
    request_slots: Arc<Semaphore>,
    event_stream_slots: Arc<Semaphore>,
    integrity_slots: Arc<Semaphore>,
}

#[tonic::async_trait]
impl<S> RepositoryService for RepositoryApi<S>
where
    S: ImmutableStore + Send + Sync + 'static,
{
    type WatchRepositoryEventsStream = repository_event_stream::ResponseStream;

    async fn list_repositories(
        &self,
        request: Request<ListRepositoriesRequest>,
    ) -> Result<Response<ListRepositoriesResponse>, Status> {
        let _admission = try_admit(&self.request_slots)?;
        let operation = async {
            let actor_id = self
                .authenticator
                .authenticate(&request, &self.auth_database)
                .await?;
            let query = request.into_inner();
            let page_size = repository_page_size(query.page_size)?;
            let cursor = decode_repository_cursor(&query.page_token)?;
            let page = list_accessible_repositories(
                &self.auth_database,
                actor_id,
                cursor.as_ref(),
                page_size,
            )
            .await
            .map_err(|error| map_listing_error(&error))?;
            let next_page_token = page
                .next_cursor()
                .map(encode_repository_cursor)
                .unwrap_or_default();
            Ok::<_, Status>(ListRepositoriesResponse {
                repositories: page.repositories().iter().map(repository_message).collect(),
                next_page_token,
            })
        };
        let page = tokio::time::timeout(MAX_CONTROL_OPERATION_DURATION, operation)
            .await
            .map_err(|_| Status::deadline_exceeded("repository listing timed out"))??;
        Ok(Response::new(page))
    }

    async fn get_repository(
        &self,
        request: Request<GetRepositoryRequest>,
    ) -> Result<Response<GetRepositoryResponse>, Status> {
        let _admission = try_admit(&self.request_slots)?;
        let operation = async {
            let actor_id = self
                .authenticator
                .authenticate(&request, &self.auth_database)
                .await?;
            let query = request.into_inner();
            let owner = ActorHandle::new(query.owner)
                .map_err(|error| Status::invalid_argument(error.to_string()))?;
            let name = RepositoryName::new(query.name)
                .map_err(|error| Status::invalid_argument(error.to_string()))?;
            let repository =
                find_accessible_repository(&self.auth_database, actor_id, &owner, &name)
                    .await
                    .map_err(|error| map_listing_error(&error))?
                    .ok_or_else(|| Status::not_found("repository was not found"))?;
            Ok::<_, Status>(GetRepositoryResponse {
                repository: Some(repository_message(&repository)),
            })
        };
        let repository = tokio::time::timeout(MAX_CONTROL_OPERATION_DURATION, operation)
            .await
            .map_err(|_| Status::deadline_exceeded("repository lookup timed out"))??;
        Ok(Response::new(repository))
    }

    async fn list_branches(
        &self,
        request: Request<ListBranchesRequest>,
    ) -> Result<Response<ListBranchesResponse>, Status> {
        let _admission = try_admit(&self.request_slots)?;
        let operation = async {
            let actor_id = self
                .authenticator
                .authenticate(&request, &self.auth_database)
                .await?;
            let query = request.into_inner();
            let owner = ActorHandle::new(query.owner)
                .map_err(|error| Status::invalid_argument(error.to_string()))?;
            let name = RepositoryName::new(query.name)
                .map_err(|error| Status::invalid_argument(error.to_string()))?;
            let page_size = repository_page_size(query.page_size)?;
            let after = decode_branch_cursor(&query.page_token)?;
            let page = list_accessible_published_branches(
                &self.auth_database,
                actor_id,
                &owner,
                &name,
                after.as_ref(),
                page_size,
            )
            .await
            .map_err(|error| map_branch_listing_error(&error))?
            .ok_or_else(|| Status::not_found("repository was not found"))?;
            let branches = page
                .branches()
                .iter()
                .map(|branch| Branch {
                    ref_name: branch.name().as_str().to_owned(),
                    head_commit_id: branch.object_id().to_string(),
                    generation: branch.generation(),
                    is_default: branch.name() == page.default_ref_name(),
                    required_approvals: branch
                        .required_approvals()
                        .map(|approvals| u32::from(approvals.get())),
                })
                .collect();
            Ok::<_, Status>(ListBranchesResponse {
                branches,
                next_page_token: page
                    .next_after()
                    .map(encode_branch_cursor)
                    .unwrap_or_default(),
            })
        };
        let page = tokio::time::timeout(MAX_CONTROL_OPERATION_DURATION, operation)
            .await
            .map_err(|_| Status::deadline_exceeded("branch listing timed out"))??;
        Ok(Response::new(page))
    }

    async fn list_repository_audit_events(
        &self,
        request: Request<ListRepositoryAuditEventsRequest>,
    ) -> Result<Response<ListRepositoryAuditEventsResponse>, Status> {
        let _admission = try_admit(&self.request_slots)?;
        let history = tokio::time::timeout(
            MAX_CONTROL_OPERATION_DURATION,
            crate::repository_audit::list(&self.auth_database, &self.authenticator, request),
        )
        .await
        .map_err(|_| Status::deadline_exceeded("repository audit listing timed out"))??;
        Ok(Response::new(history))
    }

    async fn get_repository_event_checkpoint(
        &self,
        request: Request<GetRepositoryEventCheckpointRequest>,
    ) -> Result<Response<GetRepositoryEventCheckpointResponse>, Status> {
        let _admission = try_admit(&self.request_slots)?;
        repository_event_checkpoint::get(
            &self.auth_database,
            &self.authenticator,
            request,
            &self.events.cursor_key,
        )
        .await
    }

    async fn watch_repository_events(
        &self,
        request: Request<WatchRepositoryEventsRequest>,
    ) -> Result<Response<Self::WatchRepositoryEventsStream>, Status> {
        let admission = try_admit(&self.event_stream_slots)?;
        repository_event_stream::watch(repository_event_stream::WatchContext {
            database: Arc::clone(&self.auth_database),
            authenticator: &self.authenticator,
            request,
            cursor_key: self.events.cursor_key,
            wakeups: self.events.wakeups.clone(),
            admission,
        })
        .await
        .map(Response::new)
    }

    async fn set_protected_ref(
        &self,
        request: Request<SetProtectedRefRequest>,
    ) -> Result<Response<SetProtectedRefResponse>, Status> {
        let _admission = try_admit(&self.request_slots)?;
        let operation = async {
            let actor_id = self
                .authenticator
                .authenticate(&request, &self.auth_database)
                .await?;
            let command = request.into_inner();
            let idempotency_key = command
                .idempotency_key
                .parse::<Uuid>()
                .map_err(|_| Status::invalid_argument("idempotency_key must be a UUID"))?;
            let owner = ActorHandle::new(command.owner)
                .map_err(|error| Status::invalid_argument(error.to_string()))?;
            let repository = RepositoryName::new(command.name)
                .map_err(|error| Status::invalid_argument(error.to_string()))?;
            let ref_name = GitRefName::new(command.ref_name)
                .map_err(|_| Status::invalid_argument("ref_name is invalid"))?;
            let required_approvals = command
                .required_approvals
                .map(|approvals| {
                    u16::try_from(approvals)
                        .ok()
                        .and_then(NonZeroU16::new)
                        .ok_or_else(|| {
                            Status::invalid_argument("required_approvals must be positive")
                        })
                })
                .transpose()?;
            let mut database = self.command_database.lock().await;
            let policy = set_protected_ref(
                &mut database,
                &SetProtectedRefCommand {
                    actor_id,
                    idempotency_key,
                    owner: &owner,
                    repository: &repository,
                    ref_name: &ref_name,
                    required_approvals,
                },
            )
            .await
            .map_err(|error| map_set_protected_ref_error(&error))?;
            drop(database);
            Ok::<_, Status>(SetProtectedRefResponse {
                policy: policy.map(|policy| ProtectedRefPolicyMessage {
                    ref_name: policy.ref_name().as_str().to_owned(),
                    required_approvals: u32::from(policy.required_approvals().get()),
                }),
            })
        };
        let policy = tokio::time::timeout(MAX_CONTROL_OPERATION_DURATION, operation)
            .await
            .map_err(|_| Status::deadline_exceeded("protected-ref update timed out"))??;
        Ok(Response::new(policy))
    }

    async fn issue_git_credential(
        &self,
        request: Request<IssueGitCredentialRequest>,
    ) -> Result<Response<IssueGitCredentialResponse>, Status> {
        let _admission = try_admit(&self.request_slots)?;
        let operation = async {
            let (actor_id, expiry) = self
                .authenticator
                .authenticate_deadline(&request, &self.auth_database)
                .await?;
            let expiry = expiry
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .and_then(|duration| i64::try_from(duration.as_secs()).ok())
                .ok_or_else(|| Status::unauthenticated("invalid credential deadline"))?;
            let command = request.into_inner();
            let owner = ActorHandle::new(command.owner)
                .map_err(|error| Status::invalid_argument(error.to_string()))?;
            let name = RepositoryName::new(command.name)
                .map_err(|error| Status::invalid_argument(error.to_string()))?;
            let repository_id = find_repository_by_owner_name(&self.auth_database, &owner, &name)
                .await
                .map_err(|_| Status::internal("repository lookup failed"))?
                .ok_or_else(|| Status::not_found("repository was not found"))?;
            let token = random_git_credential()?;
            let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
            let mut database = self.command_database.lock().await;
            let expires_at_unix_seconds =
                issue_git_credential(&mut database, actor_id, repository_id, digest, expiry)
                    .await
                    .map_err(|_| Status::internal("Git credential issuance failed"))?
                    .ok_or_else(|| Status::permission_denied("repository access is required"))?;
            drop(database);
            Ok::<_, Status>(IssueGitCredentialResponse {
                token,
                expires_at_unix_seconds,
            })
        };
        let issued = tokio::time::timeout(MAX_CONTROL_OPERATION_DURATION, operation)
            .await
            .map_err(|_| Status::deadline_exceeded("Git credential issuance timed out"))??;
        Ok(Response::new(issued))
    }

    async fn create_repository(
        &self,
        request: Request<CreateRepositoryRequest>,
    ) -> Result<Response<CreateRepositoryResponse>, Status> {
        let _admission = try_admit(&self.request_slots)?;
        let operation = async {
            let actor_id = self
                .authenticator
                .authenticate(&request, &self.auth_database)
                .await?;
            let command = request.into_inner();
            let idempotency_key = command
                .idempotency_key
                .parse::<Uuid>()
                .map_err(|_| Status::invalid_argument("idempotency_key must be a UUID"))?;
            let default_ref_name = GitRefName::new(command.default_ref_name)
                .map_err(|_| Status::invalid_argument("default_ref_name is invalid"))?;
            let name = RepositoryName::new(command.name)
                .map_err(|error| Status::invalid_argument(error.to_string()))?;
            let mut database = self.command_database.lock().await;
            create_repository(
                &mut database,
                actor_id,
                idempotency_key,
                &name,
                &default_ref_name,
            )
            .await
            .map_err(|error| map_creation_error(&error))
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

    async fn get_publication_receipt(
        &self,
        request: Request<GetPublicationReceiptRequest>,
    ) -> Result<Response<GetPublicationReceiptResponse>, Status> {
        let _admission = try_admit(&self.request_slots)?;
        let operation = async {
            let actor_id = self
                .authenticator
                .authenticate(&request, &self.auth_database)
                .await?;
            let query = request.into_inner();
            let repository_id = query
                .repository_id
                .parse::<Uuid>()
                .map_err(|_| Status::invalid_argument("repository_id must be a UUID"))?;
            let receipt_id = query
                .receipt_id
                .parse::<Uuid>()
                .map_err(|_| Status::invalid_argument("receipt_id must be a UUID"))?;
            let authorized = authorize_actor_repository(
                &self.auth_database,
                repository_id,
                actor_id,
                RepositoryPermission::Read,
            )
            .await
            .map_err(|_| Status::internal("receipt authorization failed"))?;
            if authorized.is_none() {
                return Err(Status::permission_denied(
                    "repository read access is required",
                ));
            }
            let receipt = find_publication_receipt(&self.auth_database, repository_id, receipt_id)
                .await
                .map_err(|error| map_receipt_error(&error))?
                .ok_or_else(|| Status::not_found("publication receipt was not found"))?;
            Ok(GetPublicationReceiptResponse {
                repository_id: receipt.repository_id().to_string(),
                receipt_id: receipt.receipt_id().to_string(),
                generation: receipt.generation(),
                actor_id: receipt.actor_id().to_string(),
                published_at_unix_seconds: receipt.published_at_unix_seconds(),
                refs: receipt
                    .refs()
                    .iter()
                    .map(|result| PublicationRefResult {
                        ref_name: result.ref_name().as_str().to_owned(),
                        previous_object_id: result.previous_object_id().map(|id| id.to_string()),
                        new_object_id: result.new_object_id().map(|id| id.to_string()),
                    })
                    .collect(),
            })
        };
        let receipt = tokio::time::timeout(MAX_CONTROL_OPERATION_DURATION, operation)
            .await
            .map_err(|_| Status::deadline_exceeded("publication receipt lookup timed out"))??;
        Ok(Response::new(receipt))
    }

    async fn check_repository(
        &self,
        request: Request<CheckRepositoryRequest>,
    ) -> Result<Response<CheckRepositoryResponse>, Status> {
        let _admission = try_admit(&self.integrity_slots)?;
        let operation = async {
            let actor_id = self
                .authenticator
                .authenticate(&request, &self.auth_database)
                .await?;
            let query = request.into_inner();
            let repository_id = query
                .repository_id
                .parse::<Uuid>()
                .map_err(|_| Status::invalid_argument("repository_id must be a UUID"))?;
            let authorized = authorize_actor_repository(
                &self.auth_database,
                repository_id,
                actor_id,
                RepositoryPermission::Read,
            )
            .await
            .map_err(|_| Status::internal("repository authorization failed"))?;
            if authorized.is_none() {
                return Err(Status::permission_denied(
                    "repository read access is required",
                ));
            }
            let report = check_repository(
                &self.auth_database,
                self.authority.as_ref(),
                &self.object_reader,
                repository_id,
                if query.repair_cache {
                    IntegrityMode::RepairCaches
                } else {
                    IntegrityMode::Check
                },
            )
            .await
            .map_err(|error| map_integrity_error(&error))?;
            Ok(CheckRepositoryResponse {
                repository_id: repository_id.to_string(),
                ref_count: u64::try_from(report.ref_count).unwrap_or(u64::MAX),
                object_count: u64::try_from(report.object_count).unwrap_or(u64::MAX),
                object_bytes: report.object_bytes,
                cache_refresh_attempted: query.repair_cache,
            })
        };
        let report = tokio::time::timeout(MAX_INTEGRITY_OPERATION_DURATION, operation)
            .await
            .map_err(|_| Status::deadline_exceeded("repository integrity check timed out"))??;
        Ok(Response::new(report))
    }
}

fn random_git_credential() -> Result<String, Status> {
    let mut random = [0_u8; GIT_CREDENTIAL_RANDOM_BYTES];
    getrandom::fill(&mut random)
        .map_err(|_| Status::internal("secure random generation failed"))?;
    Ok(format!("forge_git_{}", URL_SAFE_NO_PAD.encode(random)))
}

fn repository_page_size(requested: u32) -> Result<NonZeroU32, Status> {
    let page_size = if requested == 0 {
        DEFAULT_REPOSITORY_PAGE_SIZE
    } else {
        requested
    };
    if page_size > MAX_REPOSITORY_PAGE_SIZE {
        return Err(Status::invalid_argument(format!(
            "page_size exceeds maximum {MAX_REPOSITORY_PAGE_SIZE}"
        )));
    }
    NonZeroU32::new(page_size).ok_or_else(|| Status::internal("repository page size is zero"))
}

fn encode_repository_cursor(cursor: &RepositoryListCursor) -> String {
    URL_SAFE_NO_PAD.encode(format!(
        "{}:{}:{}",
        cursor.owner().as_str(),
        cursor.name().as_str(),
        cursor.repository_id()
    ))
}

fn decode_repository_cursor(token: &str) -> Result<Option<RepositoryListCursor>, Status> {
    if token.is_empty() {
        return Ok(None);
    }
    if token.len() > MAX_REPOSITORY_PAGE_TOKEN_BYTES {
        return Err(Status::invalid_argument("page_token is invalid"));
    }
    let decoded = URL_SAFE_NO_PAD
        .decode(token)
        .map_err(|_| Status::invalid_argument("page_token is invalid"))?;
    let decoded = std::str::from_utf8(&decoded)
        .map_err(|_| Status::invalid_argument("page_token is invalid"))?;
    let mut components = decoded.split(':');
    let owner = components
        .next()
        .ok_or_else(|| Status::invalid_argument("page_token is invalid"))?;
    let name = components
        .next()
        .ok_or_else(|| Status::invalid_argument("page_token is invalid"))?;
    let repository_id = components
        .next()
        .ok_or_else(|| Status::invalid_argument("page_token is invalid"))?;
    if components.next().is_some() {
        return Err(Status::invalid_argument("page_token is invalid"));
    }
    let owner = ActorHandle::new(owner.to_owned())
        .map_err(|_| Status::invalid_argument("page_token is invalid"))?;
    let name = RepositoryName::new(name.to_owned())
        .map_err(|_| Status::invalid_argument("page_token is invalid"))?;
    let repository_id = repository_id
        .parse::<Uuid>()
        .map_err(|_| Status::invalid_argument("page_token is invalid"))?;
    Ok(Some(RepositoryListCursor::new(owner, name, repository_id)))
}

fn encode_branch_cursor(name: &GitRefName) -> String {
    URL_SAFE_NO_PAD.encode(name.as_str())
}

fn decode_branch_cursor(token: &str) -> Result<Option<GitRefName>, Status> {
    if token.is_empty() {
        return Ok(None);
    }
    if token.len() > MAX_BRANCH_PAGE_TOKEN_BYTES {
        return Err(Status::invalid_argument("page_token is invalid"));
    }
    let decoded = URL_SAFE_NO_PAD
        .decode(token)
        .map_err(|_| Status::invalid_argument("page_token is invalid"))?;
    let decoded = String::from_utf8(decoded)
        .map_err(|_| Status::invalid_argument("page_token is invalid"))?;
    let name =
        GitRefName::new(decoded).map_err(|_| Status::invalid_argument("page_token is invalid"))?;
    if !name.as_str().starts_with("refs/heads/") {
        return Err(Status::invalid_argument("page_token is invalid"));
    }
    Ok(Some(name))
}

fn repository_message(repository: &AccessibleRepository) -> RepositoryMessage {
    RepositoryMessage {
        repository_id: repository.repository_id().to_string(),
        owner: repository.owner().as_str().to_owned(),
        name: repository.name().as_str().to_owned(),
        default_ref_name: repository.default_ref_name().as_str().to_owned(),
        permission: match repository.permission() {
            RepositoryPermission::Read => RepositoryPermissionMessage::Read as i32,
            RepositoryPermission::Write => RepositoryPermissionMessage::Write as i32,
        },
        default_head: repository
            .default_head()
            .map(|head| RepositoryDefaultHeadMessage {
                commit_id: head.object_id().to_string(),
                generation: head.generation(),
            }),
    }
}

fn try_admit(slots: &Arc<Semaphore>) -> Result<OwnedSemaphorePermit, Status> {
    Arc::clone(slots)
        .try_acquire_owned()
        .map_err(|_| Status::resource_exhausted("repository command capacity is exhausted"))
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

fn map_listing_error(error: &RepositoryListingError) -> Status {
    match error {
        RepositoryListingError::InvalidStoredMetadata => {
            Status::data_loss("stored repository metadata is invalid")
        }
        RepositoryListingError::Database(_) => {
            Status::unavailable("repository metadata could not be read")
        }
    }
}

fn map_branch_listing_error(error: &RepositoryRefError) -> Status {
    match error {
        RepositoryRefError::InvalidCatalog => {
            Status::data_loss("stored repository branch metadata is invalid")
        }
        RepositoryRefError::LimitExceeded { .. } => {
            Status::resource_exhausted("repository exceeds the branch-list limit")
        }
        RepositoryRefError::Database(_) => {
            Status::unavailable("repository branches could not be read")
        }
    }
}

fn map_set_protected_ref_error(error: &SetProtectedRefError) -> Status {
    match error {
        SetProtectedRefError::PermissionDenied => Status::permission_denied(error.to_string()),
        SetProtectedRefError::InvalidRef
        | SetProtectedRefError::TooManyApprovals
        | SetProtectedRefError::NonDefaultRef => Status::invalid_argument(error.to_string()),
        SetProtectedRefError::RefNotFound => Status::not_found(error.to_string()),
        SetProtectedRefError::IdempotencyConflict => Status::failed_precondition(error.to_string()),
        SetProtectedRefError::InvalidStoredMetadata => {
            Status::data_loss("stored protected-ref policy is invalid")
        }
        SetProtectedRefError::Database(_) => Status::internal("protected-ref update failed"),
    }
}

fn map_receipt_error(error: &PublicationReceiptError) -> Status {
    match error {
        PublicationReceiptError::Database(_) => Status::internal("receipt lookup failed"),
        PublicationReceiptError::InvalidStoredMetadata => {
            Status::data_loss("stored publication receipt is invalid")
        }
    }
}

fn map_integrity_error(error: &RepositoryIntegrityError) -> Status {
    match error {
        RepositoryIntegrityError::NotFound => Status::not_found(error.to_string()),
        RepositoryIntegrityError::Refs(RepositoryRefError::InvalidCatalog)
        | RepositoryIntegrityError::SizeOverflow => {
            Status::data_loss("repository catalog failed integrity validation")
        }
        RepositoryIntegrityError::Refs(RepositoryRefError::LimitExceeded { .. }) => {
            Status::resource_exhausted("repository exceeds the integrity-check ref limit")
        }
        RepositoryIntegrityError::Refs(RepositoryRefError::Database(_)) => {
            Status::unavailable("repository catalog could not be read")
        }
        RepositoryIntegrityError::Graph(
            FetchGraphError::Read(
                ObjectReadError::NotFound
                | ObjectReadError::InvalidCatalog
                | ObjectReadError::InvalidPayload(_),
            )
            | FetchGraphError::KindMismatch { .. },
        ) => Status::data_loss("published repository graph failed integrity validation"),
        RepositoryIntegrityError::Graph(
            FetchGraphError::TooManyObjects { .. } | FetchGraphError::GraphTooLarge { .. },
        ) => Status::resource_exhausted("repository exceeds the integrity-check graph limit"),
        RepositoryIntegrityError::Graph(FetchGraphError::Read(ObjectReadError::Catalog(
            ObjectLookupError::InvalidCatalog,
        ))) => Status::data_loss("published object catalog failed integrity validation"),
        RepositoryIntegrityError::Graph(FetchGraphError::Read(ObjectReadError::Catalog(
            ObjectLookupError::LookupLimitExceeded { .. },
        ))) => Status::resource_exhausted("repository exceeds the object-lookup limit"),
        RepositoryIntegrityError::Graph(FetchGraphError::Read(ObjectReadError::Catalog(
            ObjectLookupError::Database(_),
        ))) => Status::unavailable("repository catalog could not be read"),
        RepositoryIntegrityError::Graph(FetchGraphError::Read(ObjectReadError::Authority(
            ObjectStoreError::Request(_),
        ))) => Status::unavailable("repository object authority could not be read"),
        RepositoryIntegrityError::Graph(FetchGraphError::Read(ObjectReadError::Authority(
            ObjectStoreError::AlreadyExists
            | ObjectStoreError::NotFound
            | ObjectStoreError::MissingChecksum
            | ObjectStoreError::ChecksumMismatch
            | ObjectStoreError::ObjectTooLarge { .. }
            | ObjectStoreError::InvalidRange,
        ))) => Status::data_loss("repository object authority failed integrity validation"),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::sync::Semaphore;
    use tonic::Code;

    use forge_objects::ObjectStoreError;

    use super::{map_integrity_error, try_admit};
    use crate::{
        ObjectReadError, git_fetch::FetchGraphError, repository_integrity::RepositoryIntegrityError,
    };

    #[test]
    fn repository_command_admission_is_bounded() -> Result<(), Box<dyn std::error::Error>> {
        let slots = Arc::new(Semaphore::new(1));
        let _permit = try_admit(&slots)?;
        let error = try_admit(&slots)
            .err()
            .ok_or("second command was admitted")?;
        assert_eq!(error.code(), Code::ResourceExhausted);
        Ok(())
    }

    #[test]
    fn integrity_status_distinguishes_corruption_and_scan_limits() {
        let missing_authority = RepositoryIntegrityError::Graph(FetchGraphError::Read(
            ObjectReadError::Authority(ObjectStoreError::NotFound),
        ));
        assert_eq!(
            map_integrity_error(&missing_authority).code(),
            Code::DataLoss
        );

        let scan_limit =
            RepositoryIntegrityError::Graph(FetchGraphError::TooManyObjects { maximum: 1 });
        assert_eq!(
            map_integrity_error(&scan_limit).code(),
            Code::ResourceExhausted
        );
    }
}
