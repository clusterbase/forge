use std::error::Error;

use forge_core::{GitObjectId, GitObjectKind, GitRefName};
use forge_objects::GitObject;
use forge_postgres::{PublicationAttemptError, PublishRefUpdate, migrate};
use uuid::Uuid;

use super::{PublicationWorkflowError, PublishObjects, command_checksum, publish_with_store};
use crate::{support::TestDatabase, test_store::MemoryStore};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

const REPOSITORY_ID: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0098);
const ATTEMPT_ID: Uuid = Uuid::from_u128(0x2000_0000_0000_0000_0000_0000_0000_0098);
const SEGMENT_ID: Uuid = Uuid::from_u128(0x3000_0000_0000_0000_0000_0000_0000_0098);
const OWNER_ID: Uuid = Uuid::from_u128(0x9000_0000_0000_0000_0000_0000_0000_0002);

#[test]
fn authenticated_workflow_audits_replays_and_semantic_rejections() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(audit_contract())
}

async fn audit_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    crate::test_support::insert_test_repository(database.client()?, REPOSITORY_ID).await?;
    let authority = MemoryStore::default();
    let accepted_graph = graph("accepted")?;
    let root = graph_root(&accepted_graph)?;
    let command = publication(ATTEMPT_ID, accepted_graph, root, None)?;
    let checksum = command_checksum(&command);
    publish_with_store(database.client_mut()?, &authority, command).await?;

    let replay = publication(ATTEMPT_ID, graph("accepted")?, root, None)?;
    assert_eq!(command_checksum(&replay), checksum);
    publish_with_store(database.client_mut()?, &authority, replay).await?;

    let conflicting_graph = graph("conflict")?;
    let conflicting_root = graph_root(&conflicting_graph)?;
    let conflict = publish_with_store(
        database.client_mut()?,
        &authority,
        publication(ATTEMPT_ID, conflicting_graph, conflicting_root, None)?,
    )
    .await;
    assert!(matches!(
        conflict,
        Err(PublicationWorkflowError::Attempt(
            PublicationAttemptError::AttemptConflict
        ))
    ));

    let unavailable = GitObjectId::from_sha1([0x98; 20]);
    let missing = publish_with_store(
        database.client_mut()?,
        &authority,
        publication(Uuid::new_v4(), Vec::new(), unavailable, Some(root))?,
    )
    .await;
    assert!(matches!(
        missing,
        Err(PublicationWorkflowError::RefTargetUnavailable { object_id })
            if object_id == unavailable
    ));

    assert_count(database.client()?, "accepted", None, 2).await?;
    assert_count(database.client()?, "rejected", Some("attempt_conflict"), 1).await?;
    assert_count(
        database.client()?,
        "rejected",
        Some("ref_target_unavailable"),
        1,
    )
    .await?;
    database.close().await
}

fn publication(
    attempt_id: Uuid,
    objects: Vec<GitObject>,
    new_object_id: GitObjectId,
    expected_object_id: Option<GitObjectId>,
) -> TestResult<PublishObjects> {
    Ok(PublishObjects {
        repository_id: REPOSITORY_ID,
        attempt_id,
        receipt_actor_id: Some(OWNER_ID),
        segment_id: if attempt_id == ATTEMPT_ID {
            SEGMENT_ID
        } else {
            Uuid::new_v4()
        },
        updates: vec![PublishRefUpdate {
            ref_name: GitRefName::new("refs/heads/main".to_owned())?,
            expected_object_id,
            new_object_id: Some(new_object_id),
        }],
        objects,
    })
}

fn graph(label: &str) -> TestResult<Vec<GitObject>> {
    let blob = GitObject::new(GitObjectKind::Blob, format!("{label}\n").into_bytes())?;
    let mut tree_body = b"100644 README.md\0".to_vec();
    tree_body.extend_from_slice(blob.id().as_bytes());
    let tree = GitObject::new(GitObjectKind::Tree, tree_body)?;
    let commit = GitObject::new(
        GitObjectKind::Commit,
        format!(
            "tree {}\nauthor Forge <forge@example.com> 0 +0000\n\
             committer Forge <forge@example.com> 0 +0000\n\n{label}\n",
            tree.id()
        )
        .into_bytes(),
    )?;
    Ok(vec![blob, tree, commit])
}

fn graph_root(objects: &[GitObject]) -> TestResult<GitObjectId> {
    objects
        .last()
        .map(|object| *object.id())
        .ok_or_else(|| "Git graph is empty".into())
}

async fn assert_count(
    client: &tokio_postgres::Client,
    outcome: &str,
    reason: Option<&str>,
    expected: i64,
) -> TestResult {
    let count: i64 = client
        .query_one(
            "SELECT COUNT(*) FROM repository_audit_events \
             WHERE repository_id = $1 AND outcome = $2 \
               AND reason IS NOT DISTINCT FROM $3",
            &[&REPOSITORY_ID, &outcome, &reason],
        )
        .await?
        .try_get(0)?;
    assert_eq!(count, expected);
    Ok(())
}
