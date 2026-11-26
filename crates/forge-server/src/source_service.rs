use std::{future::Future, sync::Arc};

use forge_core::{
    ActorHandle, GitObjectId, GitObjectKind, GitPath, GitRefName, RepositoryName,
    RepositoryPermission,
};
use forge_objects::{
    GitSignature as ParsedSignature, GitTreeEntry as ParsedTreeEntry,
    GitTreeEntryKind as ParsedTreeEntryKind, ParsedCommit, TreeParseError, parse_commit,
    parse_tree,
};
use forge_postgres::{authorize_actor_repository, find_accessible_repository, find_published_ref};
use forge_protocol::v1::{
    CompareCommitsRequest, CompareCommitsResponse, GetBlobRequest, GetCommitRequest,
    GetCommitResponse, GetTreeRequest, GetTreeResponse, GitSignature, ListCommitsRequest,
    ListCommitsResponse, TreeEntry, TreeEntryKind,
    source_service_server::{SourceService, SourceServiceServer},
};
use prost::Message as _;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_postgres::Client;
use tonic::{Request, Response, Status};
use uuid::Uuid;

use crate::{
    ControlAuthenticator, ObjectReadError, ObjectReader,
    source_blob::{BlobBody, BlobStream, blob_stream},
    source_compare::{PublishedTreeSource, compare_published_trees, comparison_response},
    source_limits::{operation_timeout, within_deadline, within_deadline_at},
    storage::ImmutableStore,
};

const MAX_SOURCE_REQUEST_BYTES: usize = 4 * 1_024;
pub(super) const MAX_SOURCE_RESPONSE_BYTES: usize = 9 * 1_024 * 1_024;
const MAX_CONCURRENT_SOURCE_QUERIES: usize = 16;
pub(super) fn service<S>(
    database: Arc<Client>,
    authority: Arc<S>,
    object_reader: Arc<ObjectReader>,
    authenticator: ControlAuthenticator,
    history_cursor_key: [u8; 32],
) -> SourceServiceServer<SourceApi<S>>
where
    S: ImmutableStore + Send + Sync + 'static,
{
    SourceServiceServer::new(SourceApi {
        database,
        authority,
        object_reader,
        authenticator,
        history_cursor_key,
        request_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_SOURCE_QUERIES)),
    })
    .max_decoding_message_size(MAX_SOURCE_REQUEST_BYTES)
    .max_encoding_message_size(MAX_SOURCE_RESPONSE_BYTES)
}

pub(super) struct SourceApi<S> {
    database: Arc<Client>,
    authority: Arc<S>,
    object_reader: Arc<ObjectReader>,
    authenticator: ControlAuthenticator,
    history_cursor_key: [u8; 32],
    request_slots: Arc<Semaphore>,
}

pub(super) struct SourceAdmission {
    _permit: OwnedSemaphorePermit,
}

struct CommitTarget {
    repository_id: Uuid,
    ref_name: GitRefName,
    commit_id: GitObjectId,
}

struct TreeQuery {
    target: CommitTarget,
    generation: i64,
    actor_id: Uuid,
}

struct BlobQuery {
    tree: TreeQuery,
    path: GitPath,
}

struct ComparisonQuery {
    base: TreeQuery,
    head: TreeQuery,
}

struct ResolvedCommitTarget {
    target: CommitTarget,
    generation: i64,
}

struct LoadedCommit {
    resolved: ResolvedCommitTarget,
    commit: ParsedCommit,
}

struct LoadedRootTree {
    resolved: ResolvedCommitTarget,
    tree_id: GitObjectId,
    entries: Vec<ParsedTreeEntry>,
}

struct ResolvedSourcePath {
    resolved: ResolvedCommitTarget,
    object_id: GitObjectId,
    kind: ParsedTreeEntryKind,
}

impl SourceAdmission {
    pub(super) fn try_acquire(slots: Arc<Semaphore>) -> Result<Arc<Self>, Status> {
        slots
            .try_acquire_owned()
            .map(|permit| Arc::new(Self { _permit: permit }))
            .map_err(|_| Status::resource_exhausted("source query capacity is exhausted"))
    }
}

#[tonic::async_trait]
impl<S> SourceService for SourceApi<S>
where
    S: ImmutableStore + Send + Sync + 'static,
{
    type GetBlobStream = BlobStream;

    async fn get_commit(
        &self,
        request: Request<GetCommitRequest>,
    ) -> Result<Response<GetCommitResponse>, Status> {
        let deadline = operation_timeout(&request);
        let operation =
            admitted_source_operation(Arc::clone(&self.request_slots), |admission| async {
                let actor_id = self
                    .authenticator
                    .authenticate(&request, &self.database)
                    .await?;
                let request = request.into_inner();
                let target = parse_commit_target(
                    &request.repository_id,
                    request.ref_name,
                    &request.commit_id,
                )?;
                self.read_commit(target, actor_id, admission).await
            });
        let response = within_deadline(deadline, operation).await?;
        Ok(Response::new(response))
    }

    async fn list_commits(
        &self,
        request: Request<ListCommitsRequest>,
    ) -> Result<Response<ListCommitsResponse>, Status> {
        let deadline = operation_timeout(&request);
        let operation =
            admitted_source_operation(Arc::clone(&self.request_slots), |admission| async {
                let actor_id = self
                    .authenticator
                    .authenticate(&request, &self.database)
                    .await?;
                let request = request.into_inner();
                let owner = ActorHandle::new(request.owner)
                    .map_err(|error| Status::invalid_argument(error.to_string()))?;
                let name = RepositoryName::new(request.repository)
                    .map_err(|error| Status::invalid_argument(error.to_string()))?;
                let repository =
                    find_accessible_repository(&self.database, actor_id, &owner, &name)
                        .await
                        .map_err(|_| Status::internal("repository lookup failed"))?
                        .ok_or_else(|| Status::not_found("repository was not found"))?;
                let ref_name = if request.ref_name.is_empty() {
                    repository.default_ref_name().clone()
                } else {
                    parse_branch_ref(request.ref_name)?
                };
                crate::source_history::read_commit_history(
                    crate::source_history::HistorySource::new(
                        &self.database,
                        self.authority.as_ref(),
                        &self.object_reader,
                        repository.repository_id(),
                        &self.history_cursor_key,
                    ),
                    ref_name,
                    &request.page_token,
                    request.page_size,
                    admission,
                )
                .await
            });
        let response = within_deadline(deadline, operation).await?;
        Ok(Response::new(response))
    }

    async fn get_tree(
        &self,
        request: Request<GetTreeRequest>,
    ) -> Result<Response<GetTreeResponse>, Status> {
        let deadline = operation_timeout(&request);
        let operation =
            admitted_source_operation(Arc::clone(&self.request_slots), |admission| async {
                let actor_id = self
                    .authenticator
                    .authenticate(&request, &self.database)
                    .await?;
                let request = request.into_inner();
                if request.generation <= 0 {
                    return Err(Status::invalid_argument("generation must be positive"));
                }
                let target = parse_commit_target(
                    &request.repository_id,
                    request.ref_name,
                    &request.commit_id,
                )?;
                self.read_tree(
                    TreeQuery {
                        target,
                        generation: request.generation,
                        actor_id,
                    },
                    parse_git_path(request.path)?,
                    admission,
                )
                .await
            });
        let response = within_deadline(deadline, operation).await?;
        Ok(Response::new(response))
    }

    async fn get_blob(
        &self,
        request: Request<GetBlobRequest>,
    ) -> Result<Response<Self::GetBlobStream>, Status> {
        let deadline = tokio::time::Instant::now() + operation_timeout(&request);
        let operation =
            admitted_source_operation(Arc::clone(&self.request_slots), |admission| async {
                let actor_id = self
                    .authenticator
                    .authenticate(&request, &self.database)
                    .await?;
                let request = request.into_inner();
                if request.generation <= 0 {
                    return Err(Status::invalid_argument("generation must be positive"));
                }
                let target = parse_commit_target(
                    &request.repository_id,
                    request.ref_name,
                    &request.commit_id,
                )?;
                let path = parse_git_path(request.path)?;
                if path.is_root() {
                    return Err(Status::invalid_argument("blob path must not be empty"));
                }
                self.read_blob(
                    BlobQuery {
                        tree: TreeQuery {
                            target,
                            generation: request.generation,
                            actor_id,
                        },
                        path,
                    },
                    admission,
                )
                .await
            });
        let loaded = within_deadline_at(deadline, operation).await?;
        Ok(Response::new(blob_stream(loaded, deadline)))
    }

    async fn compare_commits(
        &self,
        request: Request<CompareCommitsRequest>,
    ) -> Result<Response<CompareCommitsResponse>, Status> {
        let deadline = operation_timeout(&request);
        let operation =
            admitted_source_operation(Arc::clone(&self.request_slots), |admission| async {
                let actor_id = self
                    .authenticator
                    .authenticate(&request, &self.database)
                    .await?;
                let request = request.into_inner();
                if request.base_generation <= 0 || request.head_generation <= 0 {
                    return Err(Status::invalid_argument("generations must be positive"));
                }
                let base = parse_commit_target(
                    &request.repository_id,
                    request.base_ref_name,
                    &request.base_commit_id,
                )?;
                let head = parse_commit_target(
                    &request.repository_id,
                    request.head_ref_name,
                    &request.head_commit_id,
                )?;
                self.read_comparison(
                    ComparisonQuery {
                        base: TreeQuery {
                            target: base,
                            generation: request.base_generation,
                            actor_id,
                        },
                        head: TreeQuery {
                            target: head,
                            generation: request.head_generation,
                            actor_id,
                        },
                    },
                    admission,
                )
                .await
            });
        let response = within_deadline(deadline, operation).await?;
        Ok(Response::new(response))
    }
}

pub(super) async fn admitted_source_operation<T, F, Fut>(
    slots: Arc<Semaphore>,
    operation: F,
) -> Result<T, Status>
where
    F: FnOnce(Arc<SourceAdmission>) -> Fut,
    Fut: Future<Output = Result<T, Status>>,
{
    let admission = SourceAdmission::try_acquire(slots)?;
    operation(admission).await
}

impl<S> SourceApi<S>
where
    S: ImmutableStore + Send + Sync + 'static,
{
    async fn read_commit(
        &self,
        target: CommitTarget,
        actor_id: Uuid,
        admission: Arc<SourceAdmission>,
    ) -> Result<GetCommitResponse, Status> {
        let resolved = self.resolve_published_commit(target, actor_id).await?;
        let loaded = self.load_commit(resolved, &admission).await?;
        tokio::task::spawn_blocking(move || {
            let _admission = admission;
            Ok(commit_response(&loaded))
        })
        .await
        .map_err(|_| Status::internal("commit response builder stopped unexpectedly"))?
    }

    async fn read_tree(
        &self,
        query: TreeQuery,
        path: GitPath,
        admission: Arc<SourceAdmission>,
    ) -> Result<GetTreeResponse, Status> {
        let resolved = self
            .resolve_published_commit(query.target, query.actor_id)
            .await?;
        if resolved.generation != query.generation {
            return Err(Status::failed_precondition(
                "requested publication generation is stale",
            ));
        }
        let loaded = self.load_commit(resolved, &admission).await?;
        let response_path = path.as_bytes().to_vec();
        let root = self.load_tree_at_path(loaded, &path, &admission).await?;
        let LoadedRootTree {
            resolved,
            tree_id,
            entries,
        } = root;
        let CommitTarget {
            ref_name,
            commit_id,
            ..
        } = resolved.target;
        let ref_name = ref_name.as_str().to_owned();
        tokio::task::spawn_blocking(move || {
            let _admission = admission;
            let response = GetTreeResponse {
                commit_id: commit_id.to_string(),
                ref_name,
                generation: query.generation,
                tree_id: tree_id.to_string(),
                entries: entries.iter().map(tree_entry).collect(),
                path: response_path,
            };
            bounded_tree_response(response, MAX_SOURCE_RESPONSE_BYTES)
        })
        .await
        .map_err(|_| Status::internal("tree parser stopped unexpectedly"))?
    }

    async fn read_blob(
        &self,
        query: BlobQuery,
        admission: Arc<SourceAdmission>,
    ) -> Result<BlobBody, Status> {
        let resolved = self
            .resolve_published_commit(query.tree.target, query.tree.actor_id)
            .await?;
        if resolved.generation != query.tree.generation {
            return Err(Status::failed_precondition(
                "requested publication generation is stale",
            ));
        }
        let loaded = self.load_commit(resolved, &admission).await?;
        let resolved_path = self
            .resolve_source_path(loaded, &query.path, &admission)
            .await?;
        if resolved_path.kind != ParsedTreeEntryKind::Blob {
            return Err(Status::invalid_argument(
                "requested path does not identify a blob",
            ));
        }
        let repository_id = resolved_path.resolved.target.repository_id;
        let (kind, bytes) = self
            .object_reader
            .read_published_parts_from(
                &self.database,
                self.authority.as_ref(),
                repository_id,
                resolved_path.object_id,
            )
            .await
            .map_err(|error| map_object_read_error(&error, "blob"))?;
        if kind != GitObjectKind::Blob {
            return Err(Status::data_loss(
                "published path blob has a conflicting object kind",
            ));
        }
        Ok(BlobBody::new(bytes, admission))
    }

    async fn read_comparison(
        &self,
        query: ComparisonQuery,
        admission: Arc<SourceAdmission>,
    ) -> Result<CompareCommitsResponse, Status> {
        self.authorize_repository(query.base.target.repository_id, query.base.actor_id)
            .await?;
        let base = self.resolve_published_ref(query.base.target).await?;
        let head = self.resolve_published_ref(query.head.target).await?;
        if base.generation != query.base.generation || head.generation != query.head.generation {
            return Err(Status::failed_precondition(
                "requested publication generation is stale",
            ));
        }
        let base_commit_id = base.target.commit_id;
        let head_commit_id = head.target.commit_id;
        let base_commit = self.load_commit(base, &admission).await?;
        let changes = if base_commit_id == head_commit_id {
            drop(base_commit);
            Vec::new()
        } else {
            let head_commit = self.load_commit(head, &admission).await?;
            let repository_id = base_commit.resolved.target.repository_id;
            let base_tree_id = base_commit.commit.tree_id();
            let head_tree_id = head_commit.commit.tree_id();
            drop(base_commit);
            drop(head_commit);
            compare_published_trees(
                PublishedTreeSource {
                    database: &self.database,
                    authority: self.authority.as_ref(),
                    object_reader: &self.object_reader,
                    repository_id,
                    admission: &admission,
                },
                base_tree_id,
                head_tree_id,
                MAX_SOURCE_RESPONSE_BYTES,
            )
            .await?
        };
        tokio::task::spawn_blocking(move || {
            let _admission = admission;
            comparison_response(
                base_commit_id,
                query.base.generation,
                head_commit_id,
                query.head.generation,
                changes,
                MAX_SOURCE_RESPONSE_BYTES,
            )
        })
        .await
        .map_err(|_| Status::internal("comparison response builder stopped unexpectedly"))?
    }

    async fn load_tree_at_path(
        &self,
        loaded: LoadedCommit,
        path: &GitPath,
        admission: &Arc<SourceAdmission>,
    ) -> Result<LoadedRootTree, Status> {
        let resolved_path = self.resolve_source_path(loaded, path, admission).await?;
        if resolved_path.kind != ParsedTreeEntryKind::Tree {
            return Err(Status::invalid_argument(
                "requested path does not identify a tree",
            ));
        }
        let entries = self
            .load_tree_entries(
                resolved_path.resolved.target.repository_id,
                resolved_path.object_id,
                admission,
            )
            .await?;
        Ok(LoadedRootTree {
            resolved: resolved_path.resolved,
            tree_id: resolved_path.object_id,
            entries,
        })
    }

    async fn resolve_source_path(
        &self,
        loaded: LoadedCommit,
        path: &GitPath,
        admission: &Arc<SourceAdmission>,
    ) -> Result<ResolvedSourcePath, Status> {
        let LoadedCommit { resolved, commit } = loaded;
        let repository_id = resolved.target.repository_id;
        let mut object_id = commit.tree_id();
        drop(commit);
        let mut components = path.components().peekable();
        if components.peek().is_none() {
            return Ok(ResolvedSourcePath {
                resolved,
                object_id,
                kind: ParsedTreeEntryKind::Tree,
            });
        }
        while let Some(component) = components.next() {
            let entries = self
                .load_tree_entries(repository_id, object_id, admission)
                .await?;
            let entry = entries
                .iter()
                .find(|entry| entry.name() == component)
                .ok_or_else(|| Status::not_found("source path was not found"))?;
            let entry_id = entry.object_id();
            let entry_kind = entry.kind();
            if components.peek().is_none() {
                return Ok(ResolvedSourcePath {
                    resolved,
                    object_id: entry_id,
                    kind: entry_kind,
                });
            }
            if entry_kind != ParsedTreeEntryKind::Tree {
                return Err(Status::invalid_argument(
                    "source path crosses a non-tree entry",
                ));
            }
            object_id = entry_id;
        }
        unreachable!("the empty path returned before traversal")
    }

    async fn load_tree_entries(
        &self,
        repository_id: Uuid,
        tree_id: GitObjectId,
        admission: &Arc<SourceAdmission>,
    ) -> Result<Vec<ParsedTreeEntry>, Status> {
        let (kind, bytes) = self
            .object_reader
            .read_published_parts_from(
                &self.database,
                self.authority.as_ref(),
                repository_id,
                tree_id,
            )
            .await
            .map_err(|error| map_object_read_error(&error, "tree"))?;
        if kind != GitObjectKind::Tree {
            return Err(Status::data_loss(
                "published commit root does not identify a tree",
            ));
        }
        let parsing_admission = Arc::clone(admission);
        tokio::task::spawn_blocking(move || {
            let _admission = parsing_admission;
            let entries = parse_tree(&bytes).map_err(|error| map_tree_parse_error(&error))?;
            Ok(entries)
        })
        .await
        .map_err(|_| Status::internal("tree parser stopped unexpectedly"))?
    }

    async fn resolve_published_commit(
        &self,
        target: CommitTarget,
        actor_id: Uuid,
    ) -> Result<ResolvedCommitTarget, Status> {
        self.authorize_repository(target.repository_id, actor_id)
            .await?;
        self.resolve_published_ref(target).await
    }

    async fn authorize_repository(
        &self,
        repository_id: Uuid,
        actor_id: Uuid,
    ) -> Result<(), Status> {
        authorize_actor_repository(
            &self.database,
            repository_id,
            actor_id,
            RepositoryPermission::Read,
        )
        .await
        .map_err(|_| Status::internal("repository authorization failed"))?
        .ok_or_else(|| Status::permission_denied("repository access is denied"))?;
        Ok(())
    }

    async fn resolve_published_ref(
        &self,
        target: CommitTarget,
    ) -> Result<ResolvedCommitTarget, Status> {
        let generation = find_published_ref(&self.database, target.repository_id, &target.ref_name)
            .await
            .map_err(|_| Status::internal("repository ref lookup failed"))?
            .filter(|published| published.object_id() == target.commit_id)
            .map(|published| published.generation())
            .ok_or_else(|| Status::not_found("commit is not published at the requested ref"))?;
        Ok(ResolvedCommitTarget { target, generation })
    }

    async fn load_commit(
        &self,
        resolved: ResolvedCommitTarget,
        admission: &Arc<SourceAdmission>,
    ) -> Result<LoadedCommit, Status> {
        let (kind, bytes) = self
            .object_reader
            .read_published_parts_from(
                &self.database,
                self.authority.as_ref(),
                resolved.target.repository_id,
                resolved.target.commit_id,
            )
            .await
            .map_err(|error| map_object_read_error(&error, "commit"))?;
        if kind != GitObjectKind::Commit {
            return Err(Status::failed_precondition(
                "requested ref does not point to a commit",
            ));
        }
        let parsing_admission = Arc::clone(admission);
        tokio::task::spawn_blocking(move || {
            let _admission = parsing_admission;
            let commit = parse_commit(&bytes)
                .map_err(|_| Status::data_loss("published commit could not be decoded"))?;
            Ok(LoadedCommit { resolved, commit })
        })
        .await
        .map_err(|_| Status::internal("commit parser stopped unexpectedly"))?
    }
}

fn parse_git_path(path: Vec<u8>) -> Result<GitPath, Status> {
    GitPath::new(path).map_err(|_| Status::invalid_argument("source path is invalid or over-limit"))
}

fn parse_commit_target(
    repository_id: &str,
    ref_name: String,
    commit_id: &str,
) -> Result<CommitTarget, Status> {
    let repository_id = repository_id
        .parse::<Uuid>()
        .map_err(|_| Status::invalid_argument("repository_id must be a UUID"))?;
    let ref_name =
        GitRefName::new(ref_name).map_err(|_| Status::invalid_argument("ref_name is invalid"))?;
    if !ref_name.as_str().starts_with("refs/") {
        return Err(Status::invalid_argument("ref_name must be fully qualified"));
    }
    let commit_id = commit_id
        .parse::<GitObjectId>()
        .map_err(|_| Status::invalid_argument("commit_id must be a complete SHA-1 ID"))?;
    Ok(CommitTarget {
        repository_id,
        ref_name,
        commit_id,
    })
}

fn parse_branch_ref(ref_name: String) -> Result<GitRefName, Status> {
    let ref_name =
        GitRefName::new(ref_name).map_err(|_| Status::invalid_argument("ref_name is invalid"))?;
    if !ref_name.as_str().starts_with("refs/heads/") {
        return Err(Status::invalid_argument(
            "ref_name must identify a fully qualified branch",
        ));
    }
    Ok(ref_name)
}

pub(super) fn signature(signature: &ParsedSignature) -> GitSignature {
    GitSignature {
        name: signature.name().to_vec(),
        email: signature.email().to_vec(),
        timestamp_seconds: signature.timestamp_seconds(),
        timezone_offset_seconds: signature.timezone_offset_seconds(),
    }
}

fn commit_response(loaded: &LoadedCommit) -> GetCommitResponse {
    let commit = &loaded.commit;
    GetCommitResponse {
        commit_id: loaded.resolved.target.commit_id.to_string(),
        ref_name: loaded.resolved.target.ref_name.as_str().to_owned(),
        generation: loaded.resolved.generation,
        tree_id: commit.tree_id().to_string(),
        parent_ids: commit
            .parent_ids()
            .iter()
            .map(ToString::to_string)
            .collect(),
        author: Some(signature(commit.author())),
        committer: Some(signature(commit.committer())),
        encoding: commit.encoding().map(<[u8]>::to_vec),
        message: commit.message().to_vec(),
    }
}

fn tree_entry(entry: &ParsedTreeEntry) -> TreeEntry {
    TreeEntry {
        name: entry.name().to_vec(),
        object_id: entry.object_id().to_string(),
        kind: match entry.kind() {
            ParsedTreeEntryKind::Blob => TreeEntryKind::Blob,
            ParsedTreeEntryKind::Tree => TreeEntryKind::Tree,
            ParsedTreeEntryKind::Commit => TreeEntryKind::Commit,
        }
        .into(),
        mode: entry.mode(),
    }
}

fn map_tree_parse_error(error: &TreeParseError) -> Status {
    match error {
        TreeParseError::InvalidObject(_)
        | TreeParseError::InvalidName
        | TreeParseError::UnsortedOrDuplicate => {
            Status::data_loss("published tree could not be decoded")
        }
        TreeParseError::TooManyEntries { .. } => {
            Status::resource_exhausted("published tree exceeds the source-query entry limit")
        }
    }
}

pub(super) fn bounded_tree_response(
    response: GetTreeResponse,
    maximum: usize,
) -> Result<GetTreeResponse, Status> {
    if response.encoded_len() > maximum {
        return Err(Status::resource_exhausted(
            "tree response exceeds the source-query size limit",
        ));
    }
    Ok(response)
}

pub(super) fn map_object_read_error(error: &ObjectReadError, object: &str) -> Status {
    match error {
        ObjectReadError::NotFound => Status::not_found(format!("published {object} was not found")),
        ObjectReadError::InvalidCatalog | ObjectReadError::InvalidPayload(_) => {
            Status::data_loss(format!("published {object} failed integrity validation"))
        }
        ObjectReadError::Catalog(_) | ObjectReadError::Authority(_) => {
            Status::internal(format!("published {object} read failed"))
        }
    }
}
