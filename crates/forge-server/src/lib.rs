//! HTTP serving for Forge's API and Git protocol process.
use axum::{
    Router,
    body::{Bytes, to_bytes},
    extract::{DefaultBodyLimit, Path, RawQuery, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64 as _;
use forge_core::{ActorHandle, GitObjectId, RepositoryName, RepositoryPermission};
use forge_git::{
    AdvertisedRef, MAX_UPLOAD_PACK_REQUEST_BYTES, PackObject, UPLOAD_PACK_NEGOTIATION_RESPONSE,
    UploadPackError, UploadPackRequest, receive_pack_advertisement, receive_pack_atomic_rejection,
    receive_pack_protected_ref_rejection as protected_ref_rejection, receive_pack_success,
    upload_pack_advertisement,
};
use forge_objects::ImmutableObjectStore;
use forge_postgres::{
    PublishedRefSnapshot, authorize_repository, find_repository_by_owner_name,
    load_published_ref_snapshot,
};
use getrandom as _;
#[cfg(test)]
use http_body_util as _;
#[cfg(test)]
use hyper as _;
#[cfg(test)]
use hyper_util as _;
#[cfg(test)]
use prost as _;
use serde_json as _;
use sha2 as _;
use std::{collections::BTreeSet, future::Future, io, sync::Arc};
use thiserror as _;
use tokio::{net::TcpListener, sync::Semaphore};

use git_push::{PreparedPush, PushPreparationError, prepare_push};

mod actor_service;
mod change_reviews;
mod change_service;
#[cfg(test)]
mod change_service_tests;
mod change_slices;
mod change_state;
mod control_auth;
mod dependencies;
mod git_auth;
#[cfg(test)]
mod git_clone_tests;
mod git_fetch;
mod git_push;
mod git_push_body;
#[cfg(test)]
mod git_push_tests;
mod http_routes;
mod issue_service;
mod object_reader;
mod page_token;
mod protocol_server;
mod publication_maintenance;
mod publication_observability;
mod publication_workflow;
mod repository_audit;
mod repository_event_wakeup;
mod repository_import_finalization;
mod repository_import_service;
mod repository_import_upload;
mod repository_integrity;
mod repository_service;
mod runtime;
mod source_blob;
mod source_compare;
mod source_history;
mod source_limits;
mod source_service;
#[cfg(test)]
mod source_service_tests;
#[cfg(test)]
mod source_service_unit_tests;
mod storage;
#[cfg(test)]
#[expect(
    dead_code,
    reason = "shared PostgreSQL harness exposes scenarios for multiple test modules"
)]
#[path = "../../forge-postgres/tests/support/mod.rs"]
mod support;
mod telemetry;
#[cfg(test)]
mod test_store;
#[cfg(test)]
mod test_support;
mod vm_identity;
mod web_app;

const MAX_CONCURRENT_FETCHES: usize = 2;
const MAX_CONCURRENT_PUSHES: usize = 2;
const MAX_FETCH_BODY_READ_DURATION: std::time::Duration = std::time::Duration::from_mins(1);
const MAX_THIN_PACK_BASE_LOAD_DURATION: std::time::Duration = std::time::Duration::from_secs(30);
pub(crate) struct AppState<S> {
    pub(crate) telemetry: Telemetry,
    databases: ServerDatabases,
    authority: Arc<S>,
    object_reader: Arc<ObjectReader>,
    control_authenticator: ControlAuthenticator,
    fetch_slots: Arc<Semaphore>,
    push_slots: Arc<Semaphore>,
    import_slots: Arc<Semaphore>,
    pub(crate) web_app: Option<WebApp>,
}

impl<S> Clone for AppState<S> {
    fn clone(&self) -> Self {
        Self {
            telemetry: self.telemetry.clone(),
            databases: self.databases.clone(),
            authority: Arc::clone(&self.authority),
            object_reader: Arc::clone(&self.object_reader),
            control_authenticator: self.control_authenticator.clone(),
            fetch_slots: Arc::clone(&self.fetch_slots),
            push_slots: Arc::clone(&self.push_slots),
            import_slots: Arc::clone(&self.import_slots),
            web_app: self.web_app.clone(),
        }
    }
}

pub use control_auth::ControlAuthenticator;
#[cfg(test)]
use control_auth::unused_control_authenticator;
pub use dependencies::{ServerDatabases, ServerDependencies};
pub use forge_postgres::PublishRefUpdate;
pub use object_reader::{ObjectReadError, ObjectReader};
pub use protocol_server::serve_protocols;
pub use publication_maintenance::{PublicationMaintenanceReport, maintain_publications};
pub use publication_workflow::{PublicationCoordinator, PublicationWorkflowError, PublishObjects};
pub use runtime::{RuntimeConfig, RuntimeConfigError};
pub use telemetry::{Telemetry, TelemetryError};
pub use web_app::WebApp;

struct GitAdmission {
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl GitAdmission {
    fn try_acquire(slots: Arc<Semaphore>) -> Result<Arc<Self>, tokio::sync::TryAcquireError> {
        slots
            .try_acquire_owned()
            .map(|permit| Arc::new(Self { _permit: permit }))
    }

    fn spawn<T>(
        self: &Arc<Self>,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> tokio::task::JoinHandle<T>
    where
        T: Send + 'static,
    {
        let admission = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _admission = admission;
            work()
        })
    }
}

fn router<S>(dependencies: ServerDependencies<S>) -> Router
where
    S: storage::ImmutableStore + Send + Sync + 'static,
{
    let ServerDependencies {
        telemetry,
        databases,
        authority,
        object_reader,
        control_authenticator: auth,
        history_cursor_key,
        repository_events,
        web_app,
    } = dependencies;
    let actors = actor_service::service(databases.publications.clone(), auth.clone());
    let grpc_services = tonic::service::Routes::new(actors)
        .add_service(repository_service::service(
            Arc::clone(&databases.reads),
            Arc::clone(&databases.publications),
            Arc::clone(&authority),
            Arc::clone(&object_reader),
            auth.clone(),
            repository_events,
        ))
        .add_service(repository_import_service::service(
            Arc::clone(&databases.reads),
            Arc::clone(&databases.publications),
            Arc::clone(&authority),
            auth.clone(),
        ))
        .add_service(issue_service::service(
            Arc::clone(&databases.reads),
            Arc::clone(&databases.publications),
            auth.clone(),
        ))
        .add_service(change_service::service(
            Arc::clone(&databases.reads),
            Arc::clone(&databases.publications),
            Arc::clone(&authority),
            Arc::clone(&object_reader),
            auth.clone(),
        ))
        .add_service(source_service::service(
            Arc::clone(&databases.reads),
            Arc::clone(&authority),
            Arc::clone(&object_reader),
            auth.clone(),
            history_cursor_key,
        ))
        .into_axum_router()
        .layer(tonic_web::GrpcWebLayer::new())
        .with_state::<AppState<S>>(());
    let state = AppState {
        telemetry,
        databases,
        authority,
        object_reader,
        control_authenticator: auth,
        fetch_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_FETCHES)),
        push_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_PUSHES)),
        import_slots: Arc::new(Semaphore::new(2)),
        web_app,
    };
    Router::new()
        .route("/health", get(http_routes::health))
        .route("/ready", get(http_routes::ready))
        .route("/metrics", get(http_routes::metrics))
        .route("/app-config.json", get(http_routes::web_config))
        .route("/{owner}/{repository}/info/refs", get(git_info_refs))
        .route(
            "/{owner}/{repository}/git-upload-pack",
            post(git_upload_pack).layer(DefaultBodyLimit::max(MAX_UPLOAD_PACK_REQUEST_BYTES)),
        )
        .route(
            "/{owner}/{repository}/git-receive-pack",
            post(git_receive_pack),
        )
        .merge(repository_import_upload::routes())
        .merge(grpc_services)
        .fallback(http_routes::web_fallback)
        .with_state(state)
}

/// Serves Forge until `shutdown` completes, then drains active connections.
///
/// # Errors
///
/// Returns an I/O error if the HTTP server cannot serve its listener.
pub async fn serve(
    listener: TcpListener,
    shutdown: impl Future<Output = ()> + Send + 'static,
    dependencies: ServerDependencies<ImmutableObjectStore>,
) -> io::Result<()> {
    serve_with_store(listener, shutdown, dependencies).await
}

async fn serve_with_store<S>(
    listener: TcpListener,
    shutdown: impl Future<Output = ()> + Send + 'static,
    dependencies: ServerDependencies<S>,
) -> io::Result<()>
where
    S: storage::ImmutableStore + Send + Sync + 'static,
{
    let event_wakeups = dependencies.repository_events.wakeups.clone();
    axum::serve(listener, router(dependencies))
        .with_graceful_shutdown(async move {
            shutdown.await;
            event_wakeups.shutdown();
        })
        .await
}

async fn git_info_refs<S>(
    State(state): State<AppState<S>>,
    Path((owner, repository)): Path<(String, String)>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response
where
    S: storage::ImmutableStore + Send + Sync + 'static,
{
    let (permission, receive_pack) = match query.as_deref() {
        Some("service=git-upload-pack") => (RepositoryPermission::Read, false),
        Some("service=git-receive-pack") => (RepositoryPermission::Write, true),
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    let (_, snapshot, _) =
        match authorized_snapshot(&state, &owner, &repository, &headers, permission).await {
            Ok(authorized) => authorized,
            Err(response) => return response,
        };
    let advertised = snapshot
        .refs()
        .iter()
        .map(|reference| AdvertisedRef::new(reference.object_id(), reference.name()))
        .collect::<Vec<_>>();
    let advertisement = if receive_pack {
        receive_pack_advertisement(&advertised)
    } else {
        let head = snapshot
            .head()
            .map(|reference| AdvertisedRef::new(reference.object_id(), reference.name()));
        upload_pack_advertisement(head, &advertised)
    };
    advertisement.map_or_else(
        |_| StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        |body| {
            let content_type = if receive_pack {
                "application/x-git-receive-pack-advertisement"
            } else {
                "application/x-git-upload-pack-advertisement"
            };
            (
                [
                    (header::CONTENT_TYPE, content_type),
                    (header::CACHE_CONTROL, "no-cache"),
                ],
                body,
            )
                .into_response()
        },
    )
}

async fn git_upload_pack<S>(
    State(state): State<AppState<S>>,
    Path((owner, repository)): Path<(String, String)>,
    request: Request,
) -> Response
where
    S: storage::ImmutableStore + Send + Sync + 'static,
{
    let headers = request.headers().clone();
    if headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        != Some("application/x-git-upload-pack-request")
    {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let (repository_id, snapshot, _) = match authorized_snapshot(
        &state,
        &owner,
        &repository,
        &headers,
        RepositoryPermission::Read,
    )
    .await
    {
        Ok(authorized) => authorized,
        Err(response) => return response,
    };
    let roots = snapshot
        .refs()
        .iter()
        .map(forge_postgres::PublishedRef::object_id)
        .collect();
    let Ok(admission) = GitAdmission::try_acquire(Arc::clone(&state.fetch_slots)) else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let body = match tokio::time::timeout(
        MAX_FETCH_BODY_READ_DURATION,
        to_bytes(request.into_body(), MAX_UPLOAD_PACK_REQUEST_BYTES),
    )
    .await
    {
        Ok(Ok(body)) => body,
        Ok(Err(_)) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
        Err(_) => return StatusCode::REQUEST_TIMEOUT.into_response(),
    };
    let request = match parse_upload_pack_request(&admission, &headers, body, roots).await {
        Ok(request) => request,
        Err(response) => return response,
    };
    if !request.is_done() {
        return (
            [
                (header::CONTENT_TYPE, "application/x-git-upload-pack-result"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            Bytes::from_static(UPLOAD_PACK_NEGOTIATION_RESPONSE),
        )
            .into_response();
    }
    let response = git_fetch::build_large_response(
        &admission,
        &state.databases.reads,
        state.authority.as_ref(),
        &state.object_reader,
        repository_id,
        request.wants().to_vec(),
    )
    .await;
    let Ok(file) = response else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let mut response = Response::new(git_fetch::large_response_body(file, admission));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/x-git-upload-pack-result"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

async fn parse_upload_pack_request(
    admission: &Arc<GitAdmission>,
    headers: &HeaderMap,
    body: Bytes,
    roots: BTreeSet<GitObjectId>,
) -> Result<UploadPackRequest, Response> {
    let content_encoding = match headers.get(header::CONTENT_ENCODING) {
        Some(value) => Some(
            value
                .to_str()
                .map_err(|_| StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response())?
                .to_owned(),
        ),
        None => None,
    };
    let parsed = admission
        .spawn(move || UploadPackRequest::parse_http(&body, content_encoding.as_deref(), &roots))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;
    parsed.map_err(|error| match error {
        UploadPackError::UnsupportedContentEncoding => {
            StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response()
        }
        UploadPackError::RequestTooLarge => StatusCode::PAYLOAD_TOO_LARGE.into_response(),
        _ => StatusCode::BAD_REQUEST.into_response(),
    })
}

async fn git_receive_pack<S>(
    State(state): State<AppState<S>>,
    Path((owner, repository)): Path<(String, String)>,
    request: Request,
) -> Response
where
    S: storage::ImmutableStore + Send + Sync + 'static,
{
    let (repository_id, actor_id, admission, body) =
        match receive_push_body(&state, &owner, &repository, request).await {
            Ok(request) => request,
            Err(response) => return response,
        };
    // Git probes authentication with a flush packet before streaming a request
    // that does not fit in its smart-HTTP POST buffer.
    if body.as_ref() == b"0000" {
        return receive_pack_probe_response();
    }
    let prepared = match prepare_received_push(&state, repository_id, &admission, body).await {
        Ok(prepared) => prepared,
        Err(response) => return response,
    };
    let attempt_id = uuid::Uuid::new_v4();
    let segment_id = uuid::Uuid::new_v4();
    let ref_names = prepared
        .updates
        .iter()
        .map(|update| update.ref_name.clone())
        .collect::<Vec<_>>();
    let mut publication_database = state.databases.publications.lock().await;
    let publication = PublishObjects {
        repository_id,
        attempt_id,
        receipt_actor_id: Some(actor_id),
        segment_id,
        updates: prepared.updates,
        objects: prepared.objects,
    };
    let publication_result = publication_workflow::publish_with_store(
        &mut publication_database,
        state.authority.as_ref(),
        publication,
    )
    .await;
    drop(publication_database);
    let (body, receipt_id) = match publication_result {
        Ok(_) => (receive_pack_success(&ref_names), Some(attempt_id)),
        Err(publication_workflow::PublicationWorkflowError::Publication(
            forge_postgres::PublicationError::RefConflict,
        )) => (receive_pack_atomic_rejection(&ref_names), None),
        Err(publication_workflow::PublicationWorkflowError::Publication(
            forge_postgres::PublicationError::ProtectedRef,
        )) => (protected_ref_rejection(&ref_names), None),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    body.map_or_else(
        |_| StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        |body| {
            let mut response = (
                [
                    (
                        header::CONTENT_TYPE,
                        "application/x-git-receive-pack-result",
                    ),
                    (header::CACHE_CONTROL, "no-store"),
                ],
                body,
            )
                .into_response();
            if let Some(receipt_id) = receipt_id {
                let Ok(value) = header::HeaderValue::from_str(&receipt_id.to_string()) else {
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                };
                response.headers_mut().insert(
                    header::HeaderName::from_static("x-forge-publication-receipt"),
                    value,
                );
            }
            response
        },
    )
}

fn receive_pack_probe_response() -> Response {
    (
        [
            (
                header::CONTENT_TYPE,
                "application/x-git-receive-pack-result",
            ),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Bytes::new(),
    )
        .into_response()
}

async fn prepare_received_push<S>(
    state: &AppState<S>,
    repository_id: uuid::Uuid,
    admission: &Arc<GitAdmission>,
    body: Bytes,
) -> Result<PreparedPush, Response>
where
    S: storage::ImmutableStore + Send + Sync + 'static,
{
    let retry_body = body.clone();
    let initial = admission.spawn(move || prepare_push(&body, &[])).await;
    let missing = match initial {
        Ok(Ok(prepared)) => return Ok(prepared),
        Ok(Err(PushPreparationError::Pack(forge_git::PackDecodeError::MissingBases(ids)))) => ids,
        Ok(Err(error)) => return Err(rejected_push(&error)),
        Err(_) => return Err(StatusCode::BAD_REQUEST.into_response()),
    };
    let bases = git_push::load_thin_pack_bases(
        &state.databases.reads,
        state.authority.as_ref(),
        repository_id,
        &missing,
        MAX_THIN_PACK_BASE_LOAD_DURATION,
    )
    .await
    .map_err(|error| {
        if matches!(error, git_push::ThinPackBaseError::TimedOut) {
            StatusCode::REQUEST_TIMEOUT.into_response()
        } else if error.is_request_rejection() {
            StatusCode::BAD_REQUEST.into_response()
        } else {
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    })?;
    let decoded = admission
        .spawn(move || {
            let pack_bases = bases
                .iter()
                .map(|object| PackObject::new(*object.id(), object.kind(), object.data()))
                .collect::<Vec<_>>();
            prepare_push(&retry_body, &pack_bases)
        })
        .await;
    match decoded {
        Ok(Ok(prepared)) => Ok(prepared),
        Ok(Err(error)) => Err(rejected_push(&error)),
        Err(_) => Err(StatusCode::BAD_REQUEST.into_response()),
    }
}

fn rejected_push(error: &PushPreparationError) -> Response {
    tracing::warn!(%error, "rejected Git push before publication");
    StatusCode::BAD_REQUEST.into_response()
}

async fn receive_push_body<S>(
    state: &AppState<S>,
    owner: &str,
    repository: &str,
    request: Request,
) -> Result<(uuid::Uuid, uuid::Uuid, Arc<GitAdmission>, Bytes), Response>
where
    S: Send + Sync + 'static,
{
    if request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        != Some("application/x-git-receive-pack-request")
    {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response());
    }
    let (repository_id, _, authorization) = match authorized_snapshot(
        state,
        owner,
        repository,
        request.headers(),
        RepositoryPermission::Write,
    )
    .await
    {
        Ok(authorized) => authorized,
        Err(response) => return Err(response),
    };
    let Ok(admission) = GitAdmission::try_acquire(Arc::clone(&state.push_slots)) else {
        return Err(StatusCode::SERVICE_UNAVAILABLE.into_response());
    };
    let body = git_push_body::read(request.into_body())
        .await
        .map_err(IntoResponse::into_response)?;
    Ok((repository_id, authorization.actor_id(), admission, body))
}

async fn authorized_snapshot<S>(
    state: &AppState<S>,
    owner: &str,
    repository: &str,
    headers: &HeaderMap,
    permission: RepositoryPermission,
) -> Result<
    (
        uuid::Uuid,
        PublishedRefSnapshot,
        forge_postgres::RepositoryAuthorization,
    ),
    Response,
>
where
    S: Send + Sync + 'static,
{
    let owner =
        ActorHandle::new(owner.to_owned()).map_err(|_| StatusCode::NOT_FOUND.into_response())?;
    let repository = repository.strip_suffix(".git").unwrap_or(repository);
    let repository_name = RepositoryName::new(repository.to_owned())
        .map_err(|_| StatusCode::NOT_FOUND.into_response())?;
    let repository_id =
        find_repository_by_owner_name(&state.databases.reads, &owner, &repository_name)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?
            .ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;
    let credential_digest =
        git_auth::credential_digest(headers).ok_or_else(git_auth::unauthorized)?;
    let authorization = match authorize_repository(
        &state.databases.reads,
        repository_id,
        credential_digest,
        permission,
    )
    .await
    {
        Ok(Some(authorization)) => authorization,
        Ok(None) => return Err(git_auth::unauthorized()),
        Err(_) => return Err(StatusCode::INTERNAL_SERVER_ERROR.into_response()),
    };
    load_published_ref_snapshot(&state.databases.reads, repository_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?
        .map(|snapshot| (repository_id, snapshot, authorization))
        .ok_or_else(|| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[cfg(test)]
mod tests {
    use std::{error::Error, io, sync::Arc};

    use forge_core::{GitObjectKind, GitRefName};
    use forge_objects::GitObject;
    use tokio::sync::{Semaphore, oneshot};

    use super::{
        GitAdmission,
        git_push::{PushPreparationError, validate_received_ref_target},
    };

    #[test]
    fn cancelled_handler_keeps_its_git_admission_until_blocking_work_finishes()
    -> Result<(), Box<dyn Error>> {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let slots = Arc::new(Semaphore::new(1));
                let (started_tx, started_rx) = oneshot::channel();
                let (release_tx, release_rx) = oneshot::channel();
                let admission = GitAdmission::try_acquire(Arc::clone(&slots))?;
                let worker = admission.spawn(move || {
                    let _send_result = started_tx.send(());
                    let _receive_result = release_rx.blocking_recv();
                });

                started_rx.await?;
                worker.abort();
                drop(admission);
                assert_eq!(slots.available_permits(), 0);

                release_tx
                    .send(())
                    .map_err(|()| io::Error::other("Git worker stopped before release"))?;
                worker.await?;
                assert_eq!(slots.available_permits(), 1);
                Ok(())
            })
    }

    #[test]
    fn branch_refs_require_a_received_commit_target() -> Result<(), Box<dyn Error>> {
        let blob = GitObject::new(GitObjectKind::Blob, b"not a commit".to_vec())?;
        let branch = GitRefName::new("refs/heads/main".to_owned())?;

        assert!(matches!(
            validate_received_ref_target(&branch, *blob.id(), std::slice::from_ref(&blob)),
            Err(PushPreparationError::BranchTargetNotCommit)
        ));
        Ok(())
    }
}

/// Access-token validation for Forge control APIs.
pub mod access_token;

#[cfg(test)]
#[expect(
    dead_code,
    reason = "shared token fixtures also serve integration tests"
)]
#[path = "../tests/support/token.rs"]
mod test_tokens;
