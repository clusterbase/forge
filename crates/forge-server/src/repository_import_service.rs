use std::{sync::Arc, time::Duration};

use forge_core::{ActorHandle, GitObjectId, GitRefName, RepositoryName};
use forge_postgres::{
    ImportAttemptState, ImportAttemptStatus, ImportRef, RepositoryImportError, StageImportRefPage,
    find_repository_by_owner_name, find_repository_import, stage_import_ref_page,
    start_repository_import,
};
use forge_protocol::v1::{
    BeginRepositoryImportRequest, FinalizeRepositoryImportRequest,
    FinalizeRepositoryImportResponse, GetRepositoryImportRequest, ImportRefPageReceipt,
    ImportRefPageReceipt as ImportRefPageReceiptMessage,
    ImportSegmentReceipt as ImportSegmentReceiptMessage, RepositoryImportState,
    RepositoryImportStatus, StageRepositoryImportRefsRequest,
    repository_import_service_server::{RepositoryImportService, RepositoryImportServiceServer},
};
use tokio::sync::{Mutex, Semaphore};
use tokio_postgres::Client;
use tonic::{Request, Response, Status};
use uuid::Uuid;

use crate::{
    ControlAuthenticator,
    repository_import_finalization::{
        FinalizeImport, ImportFinalizationError, finalize_repository_import,
    },
    storage::ImmutableStore,
};

const MAX_REQUEST_BYTES: usize = 512 * 1_024;
const MAX_RESPONSE_BYTES: usize = 64 * 1_024;
const MAX_OPERATION_DURATION: Duration = Duration::from_secs(10);
const MAX_CONCURRENT_OPERATIONS: usize = 4;

pub(super) fn service<S: ImmutableStore + Send + Sync + 'static>(
    auth_database: Arc<Client>,
    command_database: Arc<Mutex<Client>>,
    authority: Arc<S>,
    authenticator: ControlAuthenticator,
) -> RepositoryImportServiceServer<RepositoryImportApi<S>> {
    RepositoryImportServiceServer::new(RepositoryImportApi {
        auth_database,
        command_database,
        authority,
        authenticator,
        operation_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_OPERATIONS)),
    })
    .max_decoding_message_size(MAX_REQUEST_BYTES)
    .max_encoding_message_size(MAX_RESPONSE_BYTES)
}

pub(super) struct RepositoryImportApi<S> {
    auth_database: Arc<Client>,
    command_database: Arc<Mutex<Client>>,
    authority: Arc<S>,
    authenticator: ControlAuthenticator,
    operation_slots: Arc<Semaphore>,
}

#[tonic::async_trait]
impl<S: ImmutableStore + Send + Sync + 'static> RepositoryImportService for RepositoryImportApi<S> {
    async fn begin_repository_import(
        &self,
        request: Request<BeginRepositoryImportRequest>,
    ) -> Result<Response<RepositoryImportStatus>, Status> {
        let _admission = self
            .operation_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| Status::resource_exhausted("repository import capacity is exhausted"))?;
        let operation = async {
            let actor_id = self
                .authenticator
                .authenticate(&request, &self.auth_database)
                .await?;
            let command = request.into_inner();
            let (repository_id, attempt_id) = import_identity(
                &self.auth_database,
                command.owner,
                command.name,
                command.attempt_id,
            )
            .await?;
            let snapshot_checksum = checksum(&command.snapshot_checksum, "snapshot_checksum")?;
            let mut database = self.command_database.lock().await;
            let status = start_repository_import(
                &mut database,
                actor_id,
                repository_id,
                attempt_id,
                snapshot_checksum,
            )
            .await
            .map_err(|error| map_error(&error))?;
            drop(database);
            Ok::<_, Status>(status_message(&status))
        };
        let status = tokio::time::timeout(MAX_OPERATION_DURATION, operation)
            .await
            .map_err(|_| Status::deadline_exceeded("repository import start timed out"))??;
        Ok(Response::new(status))
    }

    async fn get_repository_import(
        &self,
        request: Request<GetRepositoryImportRequest>,
    ) -> Result<Response<RepositoryImportStatus>, Status> {
        let _admission = self
            .operation_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| Status::resource_exhausted("repository import capacity is exhausted"))?;
        let operation = async {
            let actor_id = self
                .authenticator
                .authenticate(&request, &self.auth_database)
                .await?;
            let query = request.into_inner();
            let (repository_id, attempt_id) = import_identity(
                &self.auth_database,
                query.owner,
                query.name,
                query.attempt_id,
            )
            .await?;
            let mut database = self.command_database.lock().await;
            let status = find_repository_import(&mut database, actor_id, repository_id, attempt_id)
                .await
                .map_err(|error| map_error(&error))?;
            drop(database);
            Ok::<_, Status>(status_message(&status))
        };
        let status = tokio::time::timeout(MAX_OPERATION_DURATION, operation)
            .await
            .map_err(|_| Status::deadline_exceeded("repository import lookup timed out"))??;
        Ok(Response::new(status))
    }

    async fn stage_repository_import_refs(
        &self,
        request: Request<StageRepositoryImportRefsRequest>,
    ) -> Result<Response<ImportRefPageReceipt>, Status> {
        let _admission = self
            .operation_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| Status::resource_exhausted("repository import capacity is exhausted"))?;
        let operation = async {
            let actor_id = self
                .authenticator
                .authenticate(&request, &self.auth_database)
                .await?;
            let command = request.into_inner();
            let (repository_id, attempt_id) = import_identity(
                &self.auth_database,
                command.owner,
                command.name,
                command.attempt_id,
            )
            .await?;
            let position = u16::try_from(command.position)
                .map_err(|_| Status::invalid_argument("position exceeds the import page limit"))?;
            let checksum = checksum(&command.checksum, "checksum")?;
            let refs = command
                .refs
                .into_iter()
                .map(|import_ref| {
                    Ok(ImportRef {
                        name: GitRefName::new(import_ref.ref_name)
                            .map_err(|_| Status::invalid_argument("ref_name is invalid"))?,
                        object_id: import_ref
                            .object_id
                            .parse::<GitObjectId>()
                            .map_err(|_| Status::invalid_argument("object_id is invalid"))?,
                    })
                })
                .collect::<Result<Vec<_>, Status>>()?;
            let mut database = self.command_database.lock().await;
            let receipt = stage_import_ref_page(
                &mut database,
                &StageImportRefPage {
                    actor_id,
                    repository_id,
                    attempt_id,
                    position,
                    checksum,
                    refs: &refs,
                },
            )
            .await
            .map_err(|error| map_error(&error))?;
            drop(database);
            Ok::<_, Status>(ImportRefPageReceiptMessage {
                position: u32::from(receipt.position()),
                checksum: receipt.checksum().to_vec(),
                ref_count: u64::try_from(receipt.ref_count()).unwrap_or(u64::MAX),
            })
        };
        let receipt = tokio::time::timeout(MAX_OPERATION_DURATION, operation)
            .await
            .map_err(|_| Status::deadline_exceeded("repository import ref staging timed out"))??;
        Ok(Response::new(receipt))
    }

    async fn finalize_repository_import(
        &self,
        request: Request<FinalizeRepositoryImportRequest>,
    ) -> Result<Response<FinalizeRepositoryImportResponse>, Status> {
        let _admission = self
            .operation_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| Status::resource_exhausted("repository import capacity is exhausted"))?;
        let actor_id = self
            .authenticator
            .authenticate(&request, &self.auth_database)
            .await?;
        let command = request.into_inner();
        let (repository_id, attempt_id) = import_identity(
            &self.auth_database,
            command.owner,
            command.name,
            command.attempt_id,
        )
        .await?;
        let generation = finalize_repository_import(
            &self.command_database,
            self.authority.as_ref(),
            &FinalizeImport {
                actor_id,
                repository_id,
                attempt_id,
                expected_segments: usize::try_from(command.segment_count)
                    .map_err(|_| Status::invalid_argument("segment_count is invalid"))?,
                expected_ref_pages: usize::try_from(command.ref_page_count)
                    .map_err(|_| Status::invalid_argument("ref_page_count is invalid"))?,
            },
        )
        .await
        .map_err(map_finalization_error)?;
        Ok(Response::new(FinalizeRepositoryImportResponse {
            generation,
        }))
    }
}

fn map_finalization_error(error: ImportFinalizationError) -> Status {
    match error {
        ImportFinalizationError::Import(error) => map_error(&error),
        ImportFinalizationError::Store(_) => {
            Status::unavailable("immutable import storage is unavailable")
        }
        ImportFinalizationError::Segment(_)
        | ImportFinalizationError::SegmentChecksumMismatch
        | ImportFinalizationError::CatalogMismatch
        | ImportFinalizationError::InvalidGraph
        | ImportFinalizationError::InvalidRefs => Status::data_loss(error.to_string()),
    }
}

async fn import_identity(
    database: &Client,
    owner: String,
    name: String,
    attempt_id: String,
) -> Result<(Uuid, Uuid), Status> {
    let owner =
        ActorHandle::new(owner).map_err(|error| Status::invalid_argument(error.to_string()))?;
    let name =
        RepositoryName::new(name).map_err(|error| Status::invalid_argument(error.to_string()))?;
    let attempt_id = attempt_id
        .parse::<Uuid>()
        .map_err(|_| Status::invalid_argument("attempt_id must be a UUID"))?;
    let repository_id = find_repository_by_owner_name(database, &owner, &name)
        .await
        .map_err(|_| Status::internal("repository lookup failed"))?
        .ok_or_else(|| Status::not_found("repository was not found"))?;
    Ok((repository_id, attempt_id))
}

fn checksum(value: &[u8], field: &'static str) -> Result<[u8; 32], Status> {
    value
        .try_into()
        .map_err(|_| Status::invalid_argument(format!("{field} must contain 32 bytes")))
}

fn status_message(status: &ImportAttemptStatus) -> RepositoryImportStatus {
    RepositoryImportStatus {
        repository_id: status.repository_id().to_string(),
        attempt_id: status.attempt_id().to_string(),
        state: match status.state() {
            ImportAttemptState::Active => RepositoryImportState::Active,
            ImportAttemptState::Sealed => RepositoryImportState::Sealed,
            ImportAttemptState::Published => RepositoryImportState::Published,
            ImportAttemptState::Failed => RepositoryImportState::Failed,
        }
        .into(),
        snapshot_checksum: status.snapshot_checksum().to_vec(),
        expires_at_unix_seconds: status.expires_at_unix_seconds(),
        segments: status
            .segments()
            .iter()
            .map(|receipt| ImportSegmentReceiptMessage {
                position: u32::from(receipt.position()),
                checksum: receipt.checksum().to_vec(),
                byte_length: receipt.byte_length(),
                object_count: u64::try_from(receipt.object_count()).unwrap_or(u64::MAX),
            })
            .collect(),
        ref_pages: status
            .ref_pages()
            .iter()
            .map(|receipt| ImportRefPageReceiptMessage {
                position: u32::from(receipt.position()),
                checksum: receipt.checksum().to_vec(),
                ref_count: u64::try_from(receipt.ref_count()).unwrap_or(u64::MAX),
            })
            .collect(),
    }
}

fn map_error(error: &RepositoryImportError) -> Status {
    match error {
        RepositoryImportError::PermissionDenied => Status::permission_denied(error.to_string()),
        RepositoryImportError::RepositoryNotFound | RepositoryImportError::AttemptNotFound => {
            Status::not_found(error.to_string())
        }
        RepositoryImportError::RepositoryNotEmpty
        | RepositoryImportError::AttemptConflict
        | RepositoryImportError::AttemptInProgress
        | RepositoryImportError::AttemptNotActive
        | RepositoryImportError::IncompleteManifest
        | RepositoryImportError::ItemConflict => Status::failed_precondition(error.to_string()),
        RepositoryImportError::LimitExceeded { .. } => {
            Status::resource_exhausted(error.to_string())
        }
        RepositoryImportError::InvalidStoredMetadata => {
            Status::data_loss("stored repository import metadata is invalid")
        }
        RepositoryImportError::UploadNotProtected
        | RepositoryImportError::InvalidObjectRange
        | RepositoryImportError::DuplicateObject
        | RepositoryImportError::UnsupportedSegmentFormat
        | RepositoryImportError::InvalidObjectKey
        | RepositoryImportError::ChecksumMismatch
        | RepositoryImportError::InvalidRefPage => Status::invalid_argument(error.to_string()),
        RepositoryImportError::Database(_) => Status::internal("repository import failed"),
    }
}
