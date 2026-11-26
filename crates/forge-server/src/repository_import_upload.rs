use std::{future::Future, time::Duration};

use axum::{
    Router,
    body::to_bytes,
    extract::{Path, Request, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use forge_core::{
    ActorHandle, MAX_IMPORT_SEGMENTS, MAX_SEGMENT_BYTES, RepositoryName, SEGMENT_FORMAT_VERSION,
};
use forge_objects::{ObjectStoreError, SegmentError, validate_segment};
use forge_postgres::{
    ImportSegment, ImportSegmentReceipt, ObjectPublication, PublicationAttemptError,
    RepositoryImportError, StageImportSegment, find_repository_by_owner_name,
    find_repository_import, import_segment_object_key, protect_publication_upload,
    stage_import_segment,
};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::Mutex;
use tokio_postgres::Client;
use tonic::{Code, metadata::MetadataValue};
use uuid::Uuid;

use crate::{AppState, storage::ImmutableStore};

#[cfg(test)]
mod tests;

const CONTENT_TYPE: &str = "application/x-forge-segment";
const MAX_SEGMENT_BODY_BYTES: usize = 64 * 1_024 * 1_024;
const BODY_READ_TIMEOUT: Duration = Duration::from_mins(2);
const STORE_OPERATION_TIMEOUT: Duration = Duration::from_mins(1);

pub(crate) fn routes<S>() -> Router<AppState<S>>
where
    S: ImmutableStore + Send + Sync + 'static,
{
    Router::new().route(
        "/imports/{owner}/{repository}/{attempt_id}/segments/{position}",
        post(upload).layer(axum::extract::DefaultBodyLimit::max(MAX_SEGMENT_BODY_BYTES)),
    )
}

#[derive(Debug, Error)]
pub(crate) enum ImportSegmentUploadError {
    #[error(transparent)]
    Segment(#[from] SegmentError),
    #[error(transparent)]
    Attempt(#[from] PublicationAttemptError),
    #[error(transparent)]
    Store(#[from] ObjectStoreError),
    #[error(transparent)]
    Import(#[from] RepositoryImportError),
    #[error("immutable store returned a checksum other than the uploaded bytes")]
    StoreChecksumMismatch,
    #[error("immutable segment read-back differed from the uploaded bytes")]
    ReadBackMismatch,
    #[error("repository import validation task failed")]
    ValidationTaskFailed,
    #[error("immutable store operation timed out")]
    StoreTimedOut,
}

struct PreparedSegment {
    bytes: Vec<u8>,
    checksum: [u8; 32],
    objects: Vec<ObjectPublication>,
}

pub(crate) struct StageSegmentBytes {
    pub(crate) actor_id: Uuid,
    pub(crate) repository_id: Uuid,
    pub(crate) attempt_id: Uuid,
    pub(crate) position: u16,
    pub(crate) bytes: Vec<u8>,
}

pub(crate) async fn stage_segment_bytes<S: ImmutableStore>(
    database: &Mutex<Client>,
    authority: &S,
    command: StageSegmentBytes,
) -> Result<ImportSegmentReceipt, ImportSegmentUploadError> {
    let StageSegmentBytes {
        actor_id,
        repository_id,
        attempt_id,
        position,
        bytes,
    } = command;
    if usize::from(position) >= MAX_IMPORT_SEGMENTS {
        return Err(RepositoryImportError::LimitExceeded {
            field: "segment position",
            actual: u64::from(position),
            maximum: u64::try_from(MAX_IMPORT_SEGMENTS - 1).unwrap_or(u64::MAX),
        }
        .into());
    }
    let mut command_database = database.lock().await;
    find_repository_import(&mut command_database, actor_id, repository_id, attempt_id).await?;
    let object_key = import_segment_object_key(repository_id, attempt_id, position);
    protect_publication_upload(&command_database, repository_id, attempt_id, &object_key).await?;
    drop(command_database);
    let prepared = tokio::task::spawn_blocking(move || prepare_segment(bytes))
        .await
        .map_err(|_| ImportSegmentUploadError::ValidationTaskFailed)??;
    match store_operation(authority.create(&object_key, prepared.bytes.clone())).await {
        Ok(checksum) if checksum != prepared.checksum => {
            return Err(ImportSegmentUploadError::StoreChecksumMismatch);
        }
        Ok(_) | Err(ImportSegmentUploadError::Store(ObjectStoreError::AlreadyExists)) => {}
        Err(error) => return Err(error),
    }
    let read_back = store_operation(authority.read(&object_key, prepared.bytes.len())).await?;
    if read_back != prepared.bytes {
        return Err(ImportSegmentUploadError::ReadBackMismatch);
    }
    let mut command_database = database.lock().await;
    stage_import_segment(
        &mut command_database,
        &StageImportSegment {
            actor_id,
            repository_id,
            attempt_id,
            position,
            segment: &ImportSegment {
                object_key,
                format_version: SEGMENT_FORMAT_VERSION,
                byte_length: u64::try_from(prepared.bytes.len()).unwrap_or(u64::MAX),
                checksum: prepared.checksum,
                objects: prepared.objects,
            },
        },
    )
    .await
    .map_err(Into::into)
}

fn prepare_segment(bytes: Vec<u8>) -> Result<PreparedSegment, SegmentError> {
    let index = validate_segment(&bytes)?;
    let objects = index
        .locations()
        .iter()
        .map(|location| ObjectPublication {
            id: *location.id(),
            byte_offset: location.range().start,
            byte_length: location.len(),
            kind: location.kind(),
        })
        .collect();
    Ok(PreparedSegment {
        checksum: Sha256::digest(&bytes).into(),
        bytes,
        objects,
    })
}

async fn store_operation<T>(
    operation: impl Future<Output = Result<T, ObjectStoreError>>,
) -> Result<T, ImportSegmentUploadError> {
    tokio::time::timeout(STORE_OPERATION_TIMEOUT, operation)
        .await
        .map_err(|_| ImportSegmentUploadError::StoreTimedOut)?
        .map_err(Into::into)
}

pub(crate) async fn upload<S>(
    State(state): State<AppState<S>>,
    Path((owner, repository, attempt_id, position)): Path<(String, String, String, u16)>,
    request: Request,
) -> Response
where
    S: ImmutableStore + Send + Sync + 'static,
{
    if request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        != Some(CONTENT_TYPE)
    {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let actor_id = match authenticate(&state, request.headers()).await {
        Ok(actor_id) => actor_id,
        Err(status) => return status_response(&status),
    };
    let Ok(owner) = ActorHandle::new(owner) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Ok(repository) = RepositoryName::new(repository) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let repository_id =
        match find_repository_by_owner_name(&state.databases.reads, &owner, &repository).await {
            Ok(Some(repository_id)) => repository_id,
            Ok(None) => return StatusCode::NOT_FOUND.into_response(),
            Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        };
    let Ok(attempt_id) = attempt_id.parse::<Uuid>() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Ok(_admission) = state.import_slots.clone().try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let body = match tokio::time::timeout(
        BODY_READ_TIMEOUT,
        to_bytes(
            request.into_body(),
            usize::try_from(MAX_SEGMENT_BYTES).unwrap_or(usize::MAX),
        ),
    )
    .await
    {
        Ok(Ok(body)) => body.to_vec(),
        Ok(Err(_)) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
        Err(_) => return StatusCode::REQUEST_TIMEOUT.into_response(),
    };
    match stage_segment_bytes(
        &state.databases.publications,
        state.authority.as_ref(),
        StageSegmentBytes {
            actor_id,
            repository_id,
            attempt_id,
            position,
            bytes: body,
        },
    )
    .await
    {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => error_response(&error),
    }
}

async fn authenticate<S>(
    state: &AppState<S>,
    headers: &axum::http::HeaderMap,
) -> Result<Uuid, tonic::Status>
where
    S: Send + Sync,
{
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| tonic::Status::unauthenticated("missing Hydra access token"))?;
    let mut request = tonic::Request::new(());
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(authorization)
            .map_err(|_| tonic::Status::unauthenticated("invalid Hydra access token"))?,
    );
    state
        .control_authenticator
        .authenticate(&request, &state.databases.reads)
        .await
}

fn status_response(status: &tonic::Status) -> Response {
    match status.code() {
        Code::Unauthenticated => StatusCode::UNAUTHORIZED,
        Code::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
    .into_response()
}

fn error_response(error: &ImportSegmentUploadError) -> Response {
    match error {
        ImportSegmentUploadError::Segment(_)
        | ImportSegmentUploadError::Attempt(PublicationAttemptError::InvalidUploadKey)
        | ImportSegmentUploadError::Import(
            RepositoryImportError::InvalidObjectRange
            | RepositoryImportError::DuplicateObject
            | RepositoryImportError::UnsupportedSegmentFormat
            | RepositoryImportError::InvalidObjectKey
            | RepositoryImportError::ChecksumMismatch
            | RepositoryImportError::InvalidRefPage,
        ) => StatusCode::BAD_REQUEST,
        ImportSegmentUploadError::Import(RepositoryImportError::PermissionDenied) => {
            StatusCode::FORBIDDEN
        }
        ImportSegmentUploadError::Attempt(PublicationAttemptError::RepositoryNotFound)
        | ImportSegmentUploadError::Import(RepositoryImportError::RepositoryNotFound) => {
            StatusCode::NOT_FOUND
        }
        ImportSegmentUploadError::Attempt(
            PublicationAttemptError::AttemptNotActive
            | PublicationAttemptError::AttemptInProgress
            | PublicationAttemptError::AttemptConflict,
        )
        | ImportSegmentUploadError::Import(
            RepositoryImportError::RepositoryNotEmpty
            | RepositoryImportError::AttemptConflict
            | RepositoryImportError::AttemptNotFound
            | RepositoryImportError::AttemptInProgress
            | RepositoryImportError::AttemptNotActive
            | RepositoryImportError::IncompleteManifest
            | RepositoryImportError::ItemConflict
            | RepositoryImportError::UploadNotProtected,
        ) => StatusCode::CONFLICT,
        ImportSegmentUploadError::Import(RepositoryImportError::LimitExceeded { .. }) => {
            StatusCode::PAYLOAD_TOO_LARGE
        }
        ImportSegmentUploadError::Store(ObjectStoreError::Request(_))
        | ImportSegmentUploadError::StoreTimedOut => StatusCode::SERVICE_UNAVAILABLE,
        ImportSegmentUploadError::Store(
            ObjectStoreError::AlreadyExists
            | ObjectStoreError::NotFound
            | ObjectStoreError::MissingChecksum
            | ObjectStoreError::ChecksumMismatch
            | ObjectStoreError::ObjectTooLarge { .. }
            | ObjectStoreError::InvalidRange,
        )
        | ImportSegmentUploadError::Import(
            RepositoryImportError::InvalidStoredMetadata | RepositoryImportError::Database(_),
        )
        | ImportSegmentUploadError::Attempt(
            PublicationAttemptError::Database(_)
            | PublicationAttemptError::MaintenanceLimitExceeded { .. },
        )
        | ImportSegmentUploadError::StoreChecksumMismatch
        | ImportSegmentUploadError::ReadBackMismatch
        | ImportSegmentUploadError::ValidationTaskFailed => StatusCode::INTERNAL_SERVER_ERROR,
    }
    .into_response()
}
