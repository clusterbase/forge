use std::{
    num::{NonZeroU32, NonZeroU64},
    sync::Arc,
    time::Duration,
};

use forge_core::{
    ActorHandle, ChangeIssueLink, ChangeIssueRelation as CoreRelation,
    ChangeSliceKind as CoreSliceKind, ChangeState as CoreChangeState, CollaborationContent,
    GitRefName, RepositoryName,
};
use forge_postgres::{
    ChangeLandingRecord, ChangeRecord, ChangeSliceLandingProof, ChangeSummaryRecord,
    CreateChangeCommand, CreateChangeError, FindChangeError, LandChangeCommand, LandChangeError,
    ListChangesError, SetChangeDependenciesCommand, SetChangeDependenciesError,
    change_landing_rejection_reason, create_change, find_change, find_change_landing, land_change,
    list_changes as list_change_records, record_accepted_change_landing, set_change_dependencies,
};
use forge_protocol::v1::{
    Change, ChangeIssueLink as ChangeIssueLinkMessage, ChangeIssueRelation, ChangeRevision,
    ChangeSliceKind, ChangeSliceParent as ChangeSliceParentMessage, ChangeState, ChangeSummary,
    CreateChangeRequest, CreateChangeResponse, CreateChangeReviewRequest,
    CreateChangeReviewResponse, GetChangeRequest, GetChangeResponse, ListChangeReviewsRequest,
    ListChangeReviewsResponse, ListChangesRequest, ListChangesResponse, MergeChangeRequest,
    MergeChangeResponse, SetChangeDependenciesRequest, SetChangeDependenciesResponse,
    SetChangeSlicesRequest, SetChangeSlicesResponse, SetChangeStateRequest, SetChangeStateResponse,
    change_service_server::{ChangeService, ChangeServiceServer},
};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};
use tokio_postgres::Client;
use tonic::{Request, Response, Status};
use uuid::Uuid;

use crate::{ControlAuthenticator, ObjectReader, storage::ImmutableStore};

pub(super) mod landing_preflight;
pub(crate) mod merge_objects;

use landing_preflight::audit_landing_rejection;
#[cfg(test)]
pub(super) use landing_preflight::prove_fast_forward;

const MAX_REQUEST_BYTES: usize = 72 * 1_024;
const MAX_OPERATION_DURATION: Duration = Duration::from_secs(5);
const MAX_CONCURRENT_OPERATIONS: usize = 8;
const DEFAULT_CHANGE_LIST_PAGE_SIZE: u32 = 30;
const MAX_CHANGE_LIST_PAGE_SIZE: u32 = 100;

pub(super) fn service<S>(
    auth_database: Arc<Client>,
    command_database: Arc<Mutex<Client>>,
    authority: Arc<S>,
    object_reader: Arc<ObjectReader>,
    authenticator: ControlAuthenticator,
) -> ChangeServiceServer<ChangeApi<S>>
where
    S: ImmutableStore + Send + Sync + 'static,
{
    ChangeServiceServer::new(ChangeApi {
        auth_database,
        command_database,
        authority,
        object_reader,
        authenticator,
        request_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_OPERATIONS)),
    })
    .max_decoding_message_size(MAX_REQUEST_BYTES)
}

pub(super) struct ChangeApi<S> {
    auth_database: Arc<Client>,
    command_database: Arc<Mutex<Client>>,
    authority: Arc<S>,
    object_reader: Arc<ObjectReader>,
    authenticator: ControlAuthenticator,
    request_slots: Arc<Semaphore>,
}

#[tonic::async_trait]
impl<S> ChangeService for ChangeApi<S>
where
    S: ImmutableStore + Send + Sync + 'static,
{
    async fn set_change_state(
        &self,
        request: Request<SetChangeStateRequest>,
    ) -> Result<Response<SetChangeStateResponse>, Status> {
        let _admission = admit(&self.request_slots)?;
        tokio::time::timeout(
            MAX_OPERATION_DURATION,
            crate::change_state::set(
                &self.authenticator,
                &self.auth_database,
                &self.command_database,
                request,
            ),
        )
        .await
        .map_err(|_| Status::deadline_exceeded("change state transition timed out"))?
    }

    async fn create_change_review(
        &self,
        request: Request<CreateChangeReviewRequest>,
    ) -> Result<Response<CreateChangeReviewResponse>, Status> {
        let _admission = admit(&self.request_slots)?;
        tokio::time::timeout(
            MAX_OPERATION_DURATION,
            crate::change_reviews::create(
                &self.authenticator,
                &self.auth_database,
                &self.command_database,
                request,
            ),
        )
        .await
        .map_err(|_| Status::deadline_exceeded("change review creation timed out"))?
    }

    async fn list_change_reviews(
        &self,
        request: Request<ListChangeReviewsRequest>,
    ) -> Result<Response<ListChangeReviewsResponse>, Status> {
        let _admission = admit(&self.request_slots)?;
        tokio::time::timeout(
            MAX_OPERATION_DURATION,
            crate::change_reviews::list(
                &self.authenticator,
                &self.auth_database,
                &self.command_database,
                request,
            ),
        )
        .await
        .map_err(|_| Status::deadline_exceeded("change review listing timed out"))?
    }

    async fn create_change(
        &self,
        request: Request<CreateChangeRequest>,
    ) -> Result<Response<CreateChangeResponse>, Status> {
        let _admission = admit(&self.request_slots)?;
        let operation = async {
            let access = self
                .authenticator
                .authorize_named(
                    &self.auth_database,
                    &self.command_database,
                    &request,
                    &request.get_ref().owner,
                    &request.get_ref().repository,
                )
                .await?;
            let command = request.into_inner();
            let key = command
                .idempotency_key
                .parse::<Uuid>()
                .map_err(|_| Status::invalid_argument("idempotency_key must be a UUID"))?;
            let content = CollaborationContent::change(command.title, command.body)
                .map_err(|error| Status::invalid_argument(error.to_string()))?;
            let base_ref_name = optional_ref(command.base_ref_name)?;
            let head_ref_name = GitRefName::new(command.head_ref_name)
                .map_err(|error| Status::invalid_argument(error.to_string()))?;
            let issue_links = command
                .issue_links
                .into_iter()
                .map(parse_issue_link)
                .collect::<Result<Vec<_>, _>>()?;
            let mut database = self.command_database.lock().await;
            let change = create_change(
                &mut database,
                &CreateChangeCommand {
                    actor_id: access.individual,
                    grant_actor_id: access.grant,
                    idempotency_key: key,
                    owner: &access.owner,
                    repository: &access.name,
                    content: &content,
                    base_ref_name: base_ref_name.as_ref(),
                    head_ref_name: &head_ref_name,
                    issue_links: &issue_links,
                },
            )
            .await
            .map_err(|error| map_create_error(&error))?;
            drop(database);
            Ok::<_, Status>(CreateChangeResponse {
                change: Some(change_message(&change)),
            })
        };
        let response = tokio::time::timeout(MAX_OPERATION_DURATION, operation)
            .await
            .map_err(|_| Status::deadline_exceeded("change creation timed out"))??;
        Ok(Response::new(response))
    }

    async fn get_change(
        &self,
        request: Request<GetChangeRequest>,
    ) -> Result<Response<GetChangeResponse>, Status> {
        let _admission = admit(&self.request_slots)?;
        let operation = async {
            let access = self
                .authenticator
                .authorize_named(
                    &self.auth_database,
                    &self.command_database,
                    &request,
                    &request.get_ref().owner,
                    &request.get_ref().repository,
                )
                .await?;
            let query = request.into_inner();
            let number = NonZeroU64::new(query.number)
                .ok_or_else(|| Status::invalid_argument("change number must be positive"))?;
            let change = find_change(
                &self.auth_database,
                access.grant,
                &access.owner,
                &access.name,
                number,
            )
            .await
            .map_err(|error| map_find_error(&error))?;
            Ok::<_, Status>(GetChangeResponse {
                change: Some(change_message(&change)),
            })
        };
        let response = tokio::time::timeout(MAX_OPERATION_DURATION, operation)
            .await
            .map_err(|_| Status::deadline_exceeded("change lookup timed out"))??;
        Ok(Response::new(response))
    }

    async fn merge_change(
        &self,
        request: Request<MergeChangeRequest>,
    ) -> Result<Response<MergeChangeResponse>, Status> {
        let _admission = admit(&self.request_slots)?;
        let response = tokio::time::timeout(MAX_OPERATION_DURATION, merge(self, request))
            .await
            .map_err(|_| Status::deadline_exceeded("change merge timed out"))??;
        Ok(Response::new(response))
    }

    async fn set_change_dependencies(
        &self,
        request: Request<SetChangeDependenciesRequest>,
    ) -> Result<Response<SetChangeDependenciesResponse>, Status> {
        let _admission = admit(&self.request_slots)?;
        let operation = async {
            let access = self
                .authenticator
                .authorize_named(
                    &self.auth_database,
                    &self.command_database,
                    &request,
                    &request.get_ref().owner,
                    &request.get_ref().repository,
                )
                .await?;
            let request = request.into_inner();
            let key = request
                .idempotency_key
                .parse::<Uuid>()
                .map_err(|_| Status::invalid_argument("idempotency_key must be a UUID"))?;
            let number = NonZeroU64::new(request.number)
                .ok_or_else(|| Status::invalid_argument("change number must be positive"))?;
            let dependency_numbers = request
                .dependency_numbers
                .into_iter()
                .map(|number| {
                    NonZeroU64::new(number).ok_or_else(|| {
                        Status::invalid_argument("dependency numbers must be positive")
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            let mut database = self.command_database.lock().await;
            let result = set_change_dependencies(
                &mut database,
                &SetChangeDependenciesCommand {
                    actor_id: access.individual,
                    grant_actor_id: access.grant,
                    idempotency_key: key,
                    owner: &access.owner,
                    repository: &access.name,
                    number,
                    dependency_numbers: &dependency_numbers,
                },
            )
            .await
            .map_err(|error| map_set_dependencies_error(&error))?;
            drop(database);
            Ok::<_, Status>(SetChangeDependenciesResponse {
                number: result.number().get(),
                dependency_numbers: result
                    .dependency_numbers()
                    .iter()
                    .map(|number| number.get())
                    .collect(),
            })
        };
        let response = tokio::time::timeout(MAX_OPERATION_DURATION, operation)
            .await
            .map_err(|_| Status::deadline_exceeded("change dependency update timed out"))??;
        Ok(Response::new(response))
    }

    async fn set_change_slices(
        &self,
        request: Request<SetChangeSlicesRequest>,
    ) -> Result<Response<SetChangeSlicesResponse>, Status> {
        let _admission = admit(&self.request_slots)?;
        tokio::time::timeout(
            MAX_OPERATION_DURATION,
            crate::change_slices::set(
                &self.authenticator,
                &self.auth_database,
                &self.command_database,
                request,
            ),
        )
        .await
        .map_err(|_| Status::deadline_exceeded("change slice update timed out"))?
    }

    async fn list_changes(
        &self,
        request: Request<ListChangesRequest>,
    ) -> Result<Response<ListChangesResponse>, Status> {
        let _admission = admit(&self.request_slots)?;
        let operation = async {
            let access = self
                .authenticator
                .authorize_named(
                    &self.auth_database,
                    &self.command_database,
                    &request,
                    &request.get_ref().owner,
                    &request.get_ref().repository,
                )
                .await?;
            let query = request.into_inner();
            let page_size = change_list_page_size(query.page_size)?;
            let before = change_list_page_token(&query.page_token)?;
            let page = list_change_records(
                &self.auth_database,
                access.grant,
                &access.owner,
                &access.name,
                page_size,
                before,
            )
            .await
            .map_err(|error| map_list_error(&error))?;
            Ok::<_, Status>(ListChangesResponse {
                changes: page.changes().iter().map(change_summary_message).collect(),
                next_page_token: page
                    .next_before()
                    .map_or_else(String::new, |number| number.to_string()),
            })
        };
        let response = tokio::time::timeout(MAX_OPERATION_DURATION, operation)
            .await
            .map_err(|_| Status::deadline_exceeded("change listing timed out"))??;
        Ok(Response::new(response))
    }
}

async fn merge<S>(
    api: &ChangeApi<S>,
    request: Request<MergeChangeRequest>,
) -> Result<MergeChangeResponse, Status>
where
    S: ImmutableStore + Send + Sync + 'static,
{
    let access = api
        .authenticator
        .authorize_named(
            &api.auth_database,
            &api.command_database,
            &request,
            &request.get_ref().owner,
            &request.get_ref().repository,
        )
        .await?;
    let command = request.into_inner();
    let key = command
        .idempotency_key
        .parse::<Uuid>()
        .map_err(|_| Status::invalid_argument("idempotency_key must be a UUID"))?;
    let owner = access.owner;
    let repository = access.name;
    let number = NonZeroU64::new(command.number)
        .ok_or_else(|| Status::invalid_argument("change number must be positive"))?;
    let expected_revision_number = NonZeroU64::new(command.expected_revision_number)
        .ok_or_else(|| Status::invalid_argument("expected revision number must be positive"))?;
    let change = find_change(
        &api.auth_database,
        access.grant,
        &owner,
        &repository,
        number,
    )
    .await
    .map_err(|error| map_find_error(&error))?;
    let slice_proofs = load_slice_proofs(
        &api.auth_database,
        access.grant,
        &owner,
        &repository,
        &change,
    )
    .await?;
    let mut landing_command = LandChangeCommand {
        prepared_merge: None,
        actor_id: access.individual,
        grant_actor_id: access.grant,
        idempotency_key: key,
        owner: &owner,
        repository: &repository,
        number,
        expected_revision_number,
        slices: &slice_proofs,
    };
    if let Some(response) = replay_merge(&api.auth_database, &landing_command).await? {
        return Ok(response);
    }
    let prepared = landing_preflight::prepare(
        &api.auth_database,
        api.authority.as_ref(),
        &api.object_reader,
        &change,
        &landing_command,
    )
    .await?;
    landing_command.prepared_merge = prepared.as_ref();
    let mut database = api.command_database.lock().await;
    let landing = land_change(&mut database, &landing_command)
        .await
        .map_err(|error| map_land_error(&error))?;
    drop(database);
    Ok(landing_response(landing))
}

async fn replay_merge(
    database: &Client,
    command: &LandChangeCommand<'_>,
) -> Result<Option<MergeChangeResponse>, Status> {
    let replay = match find_change_landing(database, command).await {
        Ok(replay) => replay,
        Err(error) => {
            if let Some(reason) = change_landing_rejection_reason(&error) {
                audit_landing_rejection(database, command, reason).await?;
            }
            return Err(map_land_error(&error));
        }
    };
    if let Some(landing) = replay {
        record_accepted_change_landing(database, landing.repository_id(), command)
            .await
            .map_err(|_| Status::internal("change merge audit failed"))?;
        return Ok(Some(landing_response(landing)));
    }
    Ok(None)
}

async fn load_slice_proofs(
    database: &Client,
    actor_id: Uuid,
    owner: &ActorHandle,
    repository: &RepositoryName,
    parent: &ChangeRecord,
) -> Result<Vec<ChangeSliceLandingProof>, Status> {
    let mut proofs = Vec::with_capacity(parent.slices().len());
    for slice in parent.slices() {
        let change = find_change(database, actor_id, owner, repository, slice.number())
            .await
            .map_err(|error| map_find_error(&error))?;
        let revision_number = NonZeroU64::new(change.revision().number())
            .ok_or_else(|| Status::data_loss("stored slice revision number is invalid"))?;
        proofs.push(ChangeSliceLandingProof {
            number: slice.number(),
            revision_number,
            head_commit_id: change.revision().head_commit_id(),
            kind: slice.kind(),
        });
    }
    Ok(proofs)
}

fn landing_response(landing: ChangeLandingRecord) -> MergeChangeResponse {
    MergeChangeResponse {
        change_id: landing.change_id().to_string(),
        repository_id: landing.repository_id().to_string(),
        number: landing.number(),
        revision_number: landing.revision_number(),
        head_commit_id: landing.head_commit_id().to_string(),
        generation: landing.generation(),
    }
}

fn change_list_page_size(value: u32) -> Result<NonZeroU32, Status> {
    let value = if value == 0 {
        DEFAULT_CHANGE_LIST_PAGE_SIZE
    } else {
        value
    };
    NonZeroU32::new(value)
        .filter(|size| size.get() <= MAX_CHANGE_LIST_PAGE_SIZE)
        .ok_or_else(|| {
            Status::invalid_argument(format!(
                "page_size must not exceed {MAX_CHANGE_LIST_PAGE_SIZE}"
            ))
        })
}

fn change_list_page_token(value: &str) -> Result<Option<NonZeroU64>, Status> {
    if value.is_empty() {
        return Ok(None);
    }
    value
        .parse::<u64>()
        .ok()
        .and_then(NonZeroU64::new)
        .map(Some)
        .ok_or_else(|| Status::invalid_argument("change page token is invalid"))
}

fn optional_ref(value: String) -> Result<Option<GitRefName>, Status> {
    (!value.is_empty())
        .then(|| {
            GitRefName::new(value).map_err(|error| Status::invalid_argument(error.to_string()))
        })
        .transpose()
}

fn parse_issue_link(message: ChangeIssueLinkMessage) -> Result<ChangeIssueLink, Status> {
    let number = NonZeroU64::new(message.issue_number)
        .ok_or_else(|| Status::invalid_argument("issue number must be positive"))?;
    let relation = match ChangeIssueRelation::try_from(message.relation) {
        Ok(ChangeIssueRelation::Relates) => CoreRelation::Relates,
        Ok(ChangeIssueRelation::Closes) => CoreRelation::Closes,
        Ok(ChangeIssueRelation::Unspecified) | Err(_) => {
            return Err(Status::invalid_argument(
                "issue relation must be relates or closes",
            ));
        }
    };
    Ok(ChangeIssueLink::new(number, relation))
}

fn change_message(change: &ChangeRecord) -> Change {
    let revision = change.revision();
    Change {
        change_id: change.change_id().to_string(),
        repository_id: change.repository_id().to_string(),
        number: change.number(),
        author: change.author().as_str().to_owned(),
        title: change.content().title().to_owned(),
        body: change.content().body().to_owned(),
        revision: Some(ChangeRevision {
            number: revision.number(),
            base_ref_name: revision.base_ref_name().as_str().to_owned(),
            base_commit_id: revision.base_commit_id().to_string(),
            base_generation: revision.base_generation(),
            head_ref_name: revision.head_ref_name().as_str().to_owned(),
            head_commit_id: revision.head_commit_id().to_string(),
            head_generation: revision.head_generation(),
        }),
        issue_links: change
            .issue_links()
            .iter()
            .map(|link| ChangeIssueLinkMessage {
                issue_number: link.number().get(),
                relation: match link.relation() {
                    CoreRelation::Relates => ChangeIssueRelation::Relates.into(),
                    CoreRelation::Closes => ChangeIssueRelation::Closes.into(),
                },
            })
            .collect(),
        created_at_unix_seconds: change.created_at_unix_seconds(),
        state: match change.state() {
            CoreChangeState::Open => ChangeState::Open.into(),
            CoreChangeState::Landed => ChangeState::Landed.into(),
            CoreChangeState::Closed => ChangeState::Closed.into(),
        },
        dependency_numbers: change
            .dependency_numbers()
            .iter()
            .map(|number| number.get())
            .collect(),
        slices: change
            .slices()
            .iter()
            .copied()
            .map(crate::change_slices::message)
            .collect(),
        slice_parent: change
            .slice_parent()
            .map(|parent| ChangeSliceParentMessage {
                number: parent.number().get(),
                kind: match parent.kind() {
                    CoreSliceKind::Required => ChangeSliceKind::Required.into(),
                    CoreSliceKind::Informational => ChangeSliceKind::Informational.into(),
                },
            }),
    }
}

fn change_summary_message(change: &ChangeSummaryRecord) -> ChangeSummary {
    ChangeSummary {
        change_id: change.change_id().to_string(),
        repository_id: change.repository_id().to_string(),
        number: change.number(),
        author: change.author().as_str().to_owned(),
        title: change.title().to_owned(),
        base_ref_name: change.base_ref_name().as_str().to_owned(),
        head_ref_name: change.head_ref_name().as_str().to_owned(),
        created_at_unix_seconds: change.created_at_unix_seconds(),
    }
}

fn admit(slots: &Arc<Semaphore>) -> Result<OwnedSemaphorePermit, Status> {
    Arc::clone(slots)
        .try_acquire_owned()
        .map_err(|_| Status::resource_exhausted("change operation capacity is exhausted"))
}

fn map_create_error(error: &CreateChangeError) -> Status {
    match error {
        CreateChangeError::PermissionDenied => Status::permission_denied(error.to_string()),
        CreateChangeError::IdempotencyConflict => Status::failed_precondition(error.to_string()),
        CreateChangeError::BaseNotFound | CreateChangeError::HeadNotFound => {
            Status::not_found(error.to_string())
        }
        CreateChangeError::EmptyRevision
        | CreateChangeError::DuplicateIssue
        | CreateChangeError::TooManyIssueLinks
        | CreateChangeError::InvalidBranch
        | CreateChangeError::InvalidIssueNumber => Status::invalid_argument(error.to_string()),
        CreateChangeError::IssueNotFound => Status::not_found(error.to_string()),
        CreateChangeError::InvalidStoredMetadata => {
            Status::data_loss("stored change metadata is invalid")
        }
        CreateChangeError::Database(_) => Status::internal("change creation failed"),
    }
}

fn map_find_error(error: &FindChangeError) -> Status {
    match error {
        FindChangeError::NotFound => Status::not_found(error.to_string()),
        FindChangeError::InvalidNumber => Status::invalid_argument(error.to_string()),
        FindChangeError::InvalidStoredMetadata => {
            Status::data_loss("stored change metadata is invalid")
        }
        FindChangeError::Database(_) => Status::internal("change lookup failed"),
    }
}

fn map_land_error(error: &LandChangeError) -> Status {
    match error {
        LandChangeError::PermissionDenied => Status::permission_denied(error.to_string()),
        LandChangeError::NotFound => Status::not_found(error.to_string()),
        LandChangeError::IdempotencyConflict
        | LandChangeError::NotOpen
        | LandChangeError::DependenciesNotLanded
        | LandChangeError::SliceCannotLand
        | LandChangeError::RequiredSlicesNotApproved
        | LandChangeError::ProtectedRefReviewRequired
        | LandChangeError::StaleSlices
        | LandChangeError::NonDefaultBase
        | LandChangeError::StaleRevision => Status::failed_precondition(error.to_string()),
        LandChangeError::InvalidNumber => Status::invalid_argument(error.to_string()),
        LandChangeError::InvalidStoredMetadata => {
            Status::data_loss("stored change metadata is invalid")
        }
        LandChangeError::Database(_) | LandChangeError::Publication(_) => {
            Status::internal("change merge failed")
        }
    }
}

fn map_set_dependencies_error(error: &SetChangeDependenciesError) -> Status {
    match error {
        SetChangeDependenciesError::PermissionDenied => {
            Status::permission_denied(error.to_string())
        }
        SetChangeDependenciesError::NotFound | SetChangeDependenciesError::DependencyNotFound => {
            Status::not_found(error.to_string())
        }
        SetChangeDependenciesError::IdempotencyConflict
        | SetChangeDependenciesError::NotOpen
        | SetChangeDependenciesError::Cycle => Status::failed_precondition(error.to_string()),
        SetChangeDependenciesError::DependencyGraphTooLarge => {
            Status::resource_exhausted(error.to_string())
        }
        SetChangeDependenciesError::DuplicateDependency
        | SetChangeDependenciesError::TooManyDependencies
        | SetChangeDependenciesError::InvalidNumber => Status::invalid_argument(error.to_string()),
        SetChangeDependenciesError::InvalidStoredMetadata => {
            Status::data_loss("stored change dependency metadata is invalid")
        }
        SetChangeDependenciesError::Database(_) => {
            Status::internal("change dependency update failed")
        }
    }
}

fn map_list_error(error: &ListChangesError) -> Status {
    match error {
        ListChangesError::PermissionDenied => Status::permission_denied(error.to_string()),
        ListChangesError::InvalidCursor => Status::invalid_argument(error.to_string()),
        ListChangesError::InvalidStoredMetadata => {
            Status::data_loss("stored change metadata is invalid")
        }
        ListChangesError::Database(_) => Status::internal("change listing failed"),
    }
}
