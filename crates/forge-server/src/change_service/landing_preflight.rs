use std::collections::HashSet;

use forge_core::{GitObjectId, GitObjectKind, MAX_EXTERNAL_GRAPH_REFERENCES};
use forge_objects::parse_commit;
use forge_postgres::{ChangeRecord, LandChangeCommand, record_rejected_change_landing};
use tokio_postgres::Client;
use tonic::Status;
use uuid::Uuid;

use crate::{ObjectReader, source_service::map_object_read_error, storage::ImmutableStore};

pub(crate) async fn prove_landing_ancestry<S>(
    database: &Client,
    authority: &S,
    object_reader: &ObjectReader,
    change: &ChangeRecord,
    command: &LandChangeCommand<'_>,
) -> Result<(), Status>
where
    S: ImmutableStore + Send + Sync + 'static,
{
    let required_commits = command
        .slices
        .iter()
        .map(|slice| slice.head_commit_id)
        .collect();
    prove_reachable_commits(
        database,
        authority,
        object_reader,
        change.repository_id(),
        change.revision().head_commit_id(),
        required_commits,
    )
    .await
    .map_err(|error| {
        if error.code() == tonic::Code::FailedPrecondition {
            Status::failed_precondition("change head does not contain every review slice")
        } else {
            error
        }
    })
}

pub(super) async fn audit_landing_rejection(
    client: &Client,
    command: &LandChangeCommand<'_>,
    reason: &str,
) -> Result<(), Status> {
    record_rejected_change_landing(client, command, reason)
        .await
        .map_err(|_| Status::internal("change merge audit failed"))
}

pub(crate) async fn audit_ancestry_rejection(
    client: &Client,
    command: &LandChangeCommand<'_>,
    error: &Status,
) -> Result<(), Status> {
    if error.code() == tonic::Code::FailedPrecondition {
        audit_landing_rejection(client, command, "slice_not_reachable").await?;
    }
    Ok(())
}

pub(crate) async fn prove_fast_forward<S>(
    database: &Client,
    authority: &S,
    object_reader: &ObjectReader,
    repository_id: Uuid,
    base_commit_id: GitObjectId,
    head_commit_id: GitObjectId,
) -> Result<(), Status>
where
    S: ImmutableStore + Send + Sync + 'static,
{
    prove_reachable_commits(
        database,
        authority,
        object_reader,
        repository_id,
        head_commit_id,
        HashSet::from([base_commit_id]),
    )
    .await
}

async fn prove_reachable_commits<S>(
    database: &Client,
    authority: &S,
    object_reader: &ObjectReader,
    repository_id: Uuid,
    head_commit_id: GitObjectId,
    mut required_commits: HashSet<GitObjectId>,
) -> Result<(), Status>
where
    S: ImmutableStore + Send + Sync + 'static,
{
    let missing_message = if required_commits.len() == 1 {
        "change head is not a fast-forward of its base"
    } else {
        "change head is not a fast-forward of its base or does not contain every review slice"
    };
    let mut pending = vec![head_commit_id];
    let mut visited = HashSet::new();
    while let Some(commit_id) = pending.pop() {
        required_commits.remove(&commit_id);
        if required_commits.is_empty() {
            return Ok(());
        }
        if !visited.insert(commit_id) {
            continue;
        }
        if visited.len() > MAX_EXTERNAL_GRAPH_REFERENCES {
            return Err(Status::resource_exhausted(
                "change commit ancestry exceeds the graph limit",
            ));
        }
        let (kind, bytes) = object_reader
            .read_published_parts_from(database, authority, repository_id, commit_id)
            .await
            .map_err(|error| map_object_read_error(&error, "change commit"))?;
        if kind != GitObjectKind::Commit {
            return Err(Status::data_loss(
                "change ancestry contains a non-commit object",
            ));
        }
        let commit = tokio::task::spawn_blocking(move || parse_commit(&bytes))
            .await
            .map_err(|_| Status::internal("change commit parser stopped unexpectedly"))?
            .map_err(|_| Status::data_loss("change commit could not be decoded"))?;
        if visited
            .len()
            .saturating_add(pending.len())
            .saturating_add(commit.parent_ids().len())
            > MAX_EXTERNAL_GRAPH_REFERENCES
        {
            return Err(Status::resource_exhausted(
                "change commit ancestry exceeds the graph limit",
            ));
        }
        pending.extend(commit.parent_ids().iter().rev().copied());
    }
    Err(Status::failed_precondition(missing_message))
}

pub(crate) async fn prepare<S: ImmutableStore + Send + Sync + 'static>(
    database: &Client,
    authority: &S,
    reader: &ObjectReader,
    change: &ChangeRecord,
    command: &LandChangeCommand<'_>,
) -> Result<Option<forge_postgres::ChangeMergePublication>, Status> {
    if change.state() != forge_core::ChangeState::Open {
        audit_landing_rejection(database, command, "not_open").await?;
        return Err(super::map_land_error(
            &forge_postgres::LandChangeError::NotOpen,
        ));
    }
    if change.revision().number() != command.expected_revision_number.get() {
        audit_landing_rejection(database, command, "stale_revision").await?;
        return Err(super::map_land_error(
            &forge_postgres::LandChangeError::StaleRevision,
        ));
    }
    if let Err(error) = prove_landing_ancestry(database, authority, reader, change, command).await {
        audit_ancestry_rejection(database, command, &error).await?;
        return Err(error);
    }
    let result = super::merge_objects::prepare(database, authority, reader, change).await;
    if let Err(error) = &result
        && error.code() == tonic::Code::FailedPrecondition
    {
        audit_landing_rejection(database, command, "merge_conflict").await?;
    }
    result
}
