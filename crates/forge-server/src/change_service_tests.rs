use std::{error::Error, fmt::Write as _, num::NonZeroU64, sync::Arc};

use forge_core::{
    ActorHandle, CollaborationContent, GitObjectKind, GitRefName, MAX_EXTERNAL_GRAPH_REFERENCES,
    RepositoryName,
};
use forge_objects::GitObject;
use forge_postgres::{
    CreateChangeCommand, LandChangeCommand, create_change, find_change_landing, land_change,
    migrate,
};
use tonic::Code;
use uuid::Uuid;

use super::{
    ObjectReader, PublishObjects, PublishRefUpdate,
    change_service::landing_preflight::audit_ancestry_rejection,
    change_service::prove_fast_forward,
    publication_workflow::publish_with_store,
    support::TestDatabase,
    test_store::{MemoryStore, StoreFault},
};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

const REPOSITORY_ID: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0621);
const ACTOR_ID: Uuid = Uuid::from_u128(0x4000_0000_0000_0000_0000_0000_0000_0621);

#[test]
fn merge_ancestry_accepts_descendants_and_rejects_unrelated_commits() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(merge_ancestry_contract())
}

async fn merge_ancestry_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_merge_repository(&database).await?;

    let CommitGraph {
        objects,
        base_id,
        head_id,
        unrelated_id,
        oversized_head_id,
    } = commit_graph()?;
    let authority = Arc::new(MemoryStore::default());
    publish_commit_graph(&mut database, authority.as_ref(), objects, base_id, head_id).await?;
    let cache = tempfile::tempdir()?;
    let reader = ObjectReader::new(cache.path(), 1_024 * 1_024, 1_024 * 1_024)?;
    prove_fast_forward(
        database.client()?,
        authority.as_ref(),
        &reader,
        REPOSITORY_ID,
        base_id,
        head_id,
    )
    .await?;
    prove_first_parent_priority(&database, authority.as_ref(), base_id, head_id).await?;
    let Err(unrelated_error) = prove_fast_forward(
        database.client()?,
        authority.as_ref(),
        &reader,
        REPOSITORY_ID,
        unrelated_id,
        head_id,
    )
    .await
    else {
        return Err("unrelated change head was accepted".into());
    };
    assert_eq!(unrelated_error.code(), Code::FailedPrecondition);
    let Err(oversized_error) = prove_fast_forward(
        database.client()?,
        authority.as_ref(),
        &reader,
        REPOSITORY_ID,
        base_id,
        oversized_head_id,
    )
    .await
    else {
        return Err("oversized direct-parent graph was accepted".into());
    };
    assert_eq!(oversized_error.code(), Code::ResourceExhausted);
    prove_ancestry_audit_classification(&database, &unrelated_error, &oversized_error).await?;
    prove_landing_replays_without_authority(&mut database, authority.as_ref()).await?;
    database.close().await
}

async fn prove_ancestry_audit_classification(
    database: &TestDatabase,
    unrelated_error: &tonic::Status,
    oversized_error: &tonic::Status,
) -> TestResult {
    let owner = ActorHandle::new("alice".to_owned())?;
    let repository = RepositoryName::new("project".to_owned())?;
    let command = LandChangeCommand {
        prepared_merge: None,
        grant_actor_id: ACTOR_ID,
        actor_id: ACTOR_ID,
        idempotency_key: Uuid::new_v4(),
        owner: &owner,
        repository: &repository,
        number: NonZeroU64::new(1).ok_or("positive change number")?,
        expected_revision_number: NonZeroU64::new(1).ok_or("positive revision number")?,
        slices: &[],
    };
    audit_ancestry_rejection(database.client()?, &command, unrelated_error).await?;
    audit_ancestry_rejection(database.client()?, &command, oversized_error).await?;
    let count: i64 = database
        .client()?
        .query_one(
            "SELECT COUNT(*) FROM repository_audit_events \
             WHERE repository_id = $1 AND operation = 'change.land' \
               AND outcome = 'rejected' AND reason = 'slice_not_reachable'",
            &[&REPOSITORY_ID],
        )
        .await?
        .try_get(0)?;
    assert_eq!(count, 1);
    Ok(())
}

async fn seed_merge_repository(database: &TestDatabase) -> TestResult {
    database
        .client()?
        .execute(
            "INSERT INTO actors (id, kind, handle) VALUES ($1, 'human', 'alice')",
            &[&ACTOR_ID],
        )
        .await?;
    database
        .client()?
        .execute(
            "INSERT INTO repositories (id, object_format, owner_actor_id, name) \
             VALUES ($1, 'sha1', $2, 'project')",
            &[&REPOSITORY_ID, &ACTOR_ID],
        )
        .await?;
    database
        .client()?
        .execute(
            "INSERT INTO repository_permissions (repository_id, actor_id, permission) \
             VALUES ($1, $2, 'write')",
            &[&REPOSITORY_ID, &ACTOR_ID],
        )
        .await?;
    Ok(())
}

async fn publish_commit_graph(
    database: &mut TestDatabase,
    authority: &MemoryStore,
    objects: Vec<GitObject>,
    base_id: forge_core::GitObjectId,
    head_id: forge_core::GitObjectId,
) -> TestResult {
    publish_with_store(
        database.client_mut()?,
        authority,
        PublishObjects {
            repository_id: REPOSITORY_ID,
            attempt_id: Uuid::new_v4(),
            receipt_actor_id: None,
            segment_id: Uuid::new_v4(),
            updates: vec![
                PublishRefUpdate {
                    ref_name: GitRefName::new("refs/heads/main".to_owned())?,
                    expected_object_id: None,
                    new_object_id: Some(base_id),
                },
                PublishRefUpdate {
                    ref_name: GitRefName::new("refs/heads/feature/change".to_owned())?,
                    expected_object_id: None,
                    new_object_id: Some(head_id),
                },
            ],
            objects,
        },
    )
    .await?;
    Ok(())
}

async fn prove_first_parent_priority(
    database: &TestDatabase,
    authority: &MemoryStore,
    base_id: forge_core::GitObjectId,
    head_id: forge_core::GitObjectId,
) -> TestResult {
    let cache = tempfile::tempdir()?;
    let reader = ObjectReader::new(cache.path(), 1_024 * 1_024, 1_024 * 1_024)?;
    reader
        .read_published_parts_from(database.client()?, authority, REPOSITORY_ID, head_id)
        .await?;
    prove_fast_forward(
        database.client()?,
        &authority.faulted(StoreFault::Read),
        &reader,
        REPOSITORY_ID,
        base_id,
        head_id,
    )
    .await?;
    Ok(())
}

async fn prove_landing_replays_without_authority(
    database: &mut TestDatabase,
    authority: &MemoryStore,
) -> TestResult {
    let owner = ActorHandle::new("alice".to_owned())?;
    let repository = RepositoryName::new("project".to_owned())?;
    let head_ref = GitRefName::new("refs/heads/feature/change".to_owned())?;
    let content = CollaborationContent::change("Replay proof".to_owned(), String::new())?;
    let change = create_change(
        database.client_mut()?,
        &CreateChangeCommand {
            grant_actor_id: ACTOR_ID,
            actor_id: ACTOR_ID,
            idempotency_key: Uuid::new_v4(),
            owner: &owner,
            repository: &repository,
            content: &content,
            base_ref_name: None,
            head_ref_name: &head_ref,
            issue_links: &[],
        },
    )
    .await?;
    let command = LandChangeCommand {
        prepared_merge: None,
        grant_actor_id: ACTOR_ID,
        actor_id: ACTOR_ID,
        idempotency_key: Uuid::new_v4(),
        owner: &owner,
        repository: &repository,
        number: NonZeroU64::new(change.number()).ok_or("change number must be positive")?,
        expected_revision_number: NonZeroU64::new(change.revision().number())
            .ok_or("revision number must be positive")?,
        slices: &[],
    };
    let cache = tempfile::tempdir()?;
    let reader = ObjectReader::new(cache.path(), 1_024 * 1_024, 1_024 * 1_024)?;
    let slots = Arc::new(tokio::sync::Semaphore::new(0));
    assert!(
        crate::change_service::merge_objects::prepare_with_slots(
            database.client()?,
            authority,
            &reader,
            &change,
            &slots
        )
        .await?
        .is_none()
    );
    let landing = land_change(database.client_mut()?, &command).await?;
    let reads_before = authority.range_read_count();
    let replayed = find_change_landing(database.client()?, &command)
        .await?
        .ok_or("durable landing was not replayed")?;
    assert_eq!(replayed, landing);
    assert_eq!(authority.range_read_count(), reads_before);
    Ok(())
}

struct CommitGraph {
    objects: Vec<GitObject>,
    base_id: forge_core::GitObjectId,
    head_id: forge_core::GitObjectId,
    unrelated_id: forge_core::GitObjectId,
    oversized_head_id: forge_core::GitObjectId,
}

fn commit_graph() -> TestResult<CommitGraph> {
    let tree = GitObject::new(GitObjectKind::Tree, Vec::new())?;
    let base = GitObject::new(
        GitObjectKind::Commit,
        format!(
            "tree {}\nauthor Forge <forge@example.com> 1 +0000\ncommitter Forge <forge@example.com> 1 +0000\n\nbase\n",
            tree.id()
        )
        .into_bytes(),
    )?;
    let side_parent = GitObject::new(
        GitObjectKind::Commit,
        format!(
            "tree {}\nauthor Forge <forge@example.com> 3 +0000\ncommitter Forge <forge@example.com> 3 +0000\n\nside parent\n",
            tree.id()
        )
        .into_bytes(),
    )?;
    let head = GitObject::new(
        GitObjectKind::Commit,
        format!(
            "tree {}\nparent {}\nparent {}\nauthor Forge <forge@example.com> 2 +0000\ncommitter Forge <forge@example.com> 2 +0000\n\nhead\n",
            tree.id(),
            base.id(),
            side_parent.id()
        )
        .into_bytes(),
    )?;
    let unrelated = GitObject::new(
        GitObjectKind::Commit,
        format!(
            "tree {}\nauthor Forge <forge@example.com> 4 +0000\ncommitter Forge <forge@example.com> 4 +0000\n\nunrelated\n",
            tree.id()
        )
        .into_bytes(),
    )?;
    let mut oversized_body = format!("tree {}\n", tree.id());
    for _ in 0..MAX_EXTERNAL_GRAPH_REFERENCES {
        writeln!(oversized_body, "parent {}", base.id())?;
    }
    oversized_body.push_str(
        "author Forge <forge@example.com> 5 +0000\ncommitter Forge <forge@example.com> 5 +0000\n\noversized\n",
    );
    let oversized_head = GitObject::new(GitObjectKind::Commit, oversized_body.into_bytes())?;
    Ok(CommitGraph {
        base_id: *base.id(),
        head_id: *head.id(),
        unrelated_id: *unrelated.id(),
        oversized_head_id: *oversized_head.id(),
        objects: vec![tree, base, side_parent, head, unrelated, oversized_head],
    })
}

mod merge_graph;
mod merge_landing;
