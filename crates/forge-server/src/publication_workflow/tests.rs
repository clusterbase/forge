use std::error::Error;

use super::*;
use crate::ObjectReader;
use forge_core::{GitObjectKind, GitRefName};
use forge_objects::validate_object_payload;
use forge_postgres::{find_published_object, migrate};

use crate::test_store::{MemoryStore, StoreFault};

use crate::support::TestDatabase;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

const REPOSITORY_ID: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0088);
const ATTEMPT_ID: Uuid = Uuid::from_u128(0x2000_0000_0000_0000_0000_0000_0000_0088);
const SEGMENT_ID: Uuid = Uuid::from_u128(0x3000_0000_0000_0000_0000_0000_0000_0088);
const FAILED_ATTEMPT_ID: Uuid = Uuid::from_u128(0x2000_0000_0000_0000_0000_0000_0000_0089);
const FAILED_SEGMENT_ID: Uuid = Uuid::from_u128(0x3000_0000_0000_0000_0000_0000_0000_0089);

#[test]
fn successful_publication_survives_total_cache_loss() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(successful_publication_contract())
}

async fn successful_publication_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(database.client()?).await?;
    let objects = real_git_graph("success")?;
    let commit_id = *objects.last().ok_or("Git graph is empty")?.id();
    let authority = MemoryStore::default();

    let receipt = publish_with_store(
        database.client_mut()?,
        &authority,
        publication(objects, commit_id)?,
    )
    .await?;
    assert_eq!(receipt.generation(), 1);
    let retry_objects = real_git_graph("success")?;
    let retry_root = graph_root(&retry_objects)?;
    let retry = publish_with_store(
        database.client_mut()?,
        &authority,
        publication(retry_objects, retry_root)?,
    )
    .await?;
    assert_eq!(retry, receipt);
    assert_eq!(authority.len().await, 1);

    let conflicting_objects = real_git_graph("conflicting retry")?;
    let conflicting_root = graph_root(&conflicting_objects)?;
    let error = require_error(
        publish_with_store(
            database.client_mut()?,
            &authority,
            publication(conflicting_objects, conflicting_root)?,
        )
        .await,
        "one attempt identity must not accept a different command",
    )?;
    assert!(matches!(
        error,
        PublicationWorkflowError::Attempt(PublicationAttemptError::AttemptConflict)
    ));
    assert_eq!(authority.len().await, 1);
    assert_published_snapshot(database.client()?, REPOSITORY_ID, commit_id, 1).await?;

    let cache_parent = tempfile::tempdir()?;
    let first_reader = ObjectReader::new(cache_parent.path(), 1_024, 4_096)?;
    assert_graph_readable(&first_reader, database.client()?, &authority, REPOSITORY_ID).await?;
    drop(first_reader);
    let replacement = ObjectReader::new(cache_parent.path(), 1_024, 4_096)?;
    assert_graph_readable(&replacement, database.client()?, &authority, REPOSITORY_ID).await?;

    publish_incremental_commit(&mut database, &authority, &replacement).await?;

    database.close().await
}

async fn publish_incremental_commit(
    database: &mut TestDatabase,
    authority: &MemoryStore,
    reader: &ObjectReader,
) -> TestResult {
    let baseline_graph = real_git_graph("success")?;
    let tree_id = *baseline_graph.get(1).ok_or("Git graph has no tree")?.id();
    let parent_id = graph_root(&baseline_graph)?;
    let commit_body = format!(
        "tree {tree_id}\nparent {parent_id}\nauthor Forge <forge@example.com> 1 +0000\ncommitter Forge <forge@example.com> 1 +0000\n\nincremental\n"
    )
    .into_bytes();
    let commit = GitObject::new(GitObjectKind::Commit, commit_body)?;
    let expected = commit.data().to_vec();
    let root = *commit.id();
    let mut objects = baseline_graph;
    objects.push(commit);
    let receipt = publish_with_store(
        database.client_mut()?,
        authority,
        publication_for(
            REPOSITORY_ID,
            identity(ATTEMPT_ID, 1),
            identity(SEGMENT_ID, 1),
            objects,
            root,
            Some(parent_id),
        )?,
    )
    .await?;
    assert_eq!(receipt.generation(), 2);
    let bytes = reader
        .read_published_from(database.client()?, authority, REPOSITORY_ID, root)
        .await?;
    assert_eq!(bytes.as_ref(), expected);
    Ok(())
}

#[test]
fn rejected_upload_terminally_fails_without_publishing() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(rejected_upload_contract())
}

async fn rejected_upload_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(database.client()?).await?;
    let objects = real_git_graph("rejected upload")?;
    let commit_id = *objects.last().ok_or("Git graph is empty")?.id();
    let authority = MemoryStore::default();
    let baseline = publish_baseline(&mut database, &authority, REPOSITORY_ID, 30).await?;
    let failing_authority = authority.faulted(StoreFault::Create);
    let command = publication_for(
        REPOSITORY_ID,
        FAILED_ATTEMPT_ID,
        FAILED_SEGMENT_ID,
        objects,
        commit_id,
        Some(baseline),
    )?;
    let error = require_error(
        publish_with_store(database.client_mut()?, &failing_authority, command).await,
        "the configured upload must fail",
    )?;
    assert!(matches!(
        error,
        PublicationWorkflowError::Store(ObjectStoreError::AlreadyExists)
    ));
    let attempt = database
        .client()?
        .query_one(
            "SELECT state, completed_at IS NOT NULL FROM publication_attempts WHERE id = $1",
            &[&FAILED_ATTEMPT_ID],
        )
        .await?;
    assert_eq!(attempt.get::<_, String>(0), "failed");
    assert!(attempt.get::<_, bool>(1));
    assert_published_snapshot(database.client()?, REPOSITORY_ID, baseline, 1).await?;
    assert!(
        find_published_object(database.client()?, REPOSITORY_ID, commit_id)
            .await?
            .is_none()
    );

    database.close().await
}

#[test]
fn failure_boundaries_leave_bytes_undiscoverable() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(failure_boundary_contract())
}

async fn failure_boundary_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    attempt_creation_failure(&mut database).await?;
    unavailable_target_failure(&mut database).await?;
    read_back_failures(&mut database).await?;
    absent_root_failure(&mut database).await?;
    dangling_graph_failure(&mut database).await?;
    database.close().await
}

async fn attempt_creation_failure(database: &mut TestDatabase) -> TestResult {
    let missing_repository = identity(REPOSITORY_ID, 10);
    let missing_attempt = identity(ATTEMPT_ID, 10);
    let missing_segment = identity(SEGMENT_ID, 10);
    let objects = real_git_graph("missing repository")?;
    let root = graph_root(&objects)?;
    let authority = MemoryStore::default();
    let error = require_error(
        publish_with_store(
            database.client_mut()?,
            &authority,
            publication_for(
                missing_repository,
                missing_attempt,
                missing_segment,
                objects,
                root,
                None,
            )?,
        )
        .await,
        "attempt creation for a missing repository must fail",
    )?;
    assert!(matches!(
        error,
        PublicationWorkflowError::Attempt(PublicationAttemptError::RepositoryNotFound)
    ));
    assert_eq!(authority.len().await, 0);
    assert_attempt_absent(database.client()?, missing_attempt).await?;
    Ok(())
}

async fn unavailable_target_failure(database: &mut TestDatabase) -> TestResult {
    let empty_repository = identity(REPOSITORY_ID, 11);
    let empty_attempt = identity(ATTEMPT_ID, 11);
    seed_repository_as(database.client()?, empty_repository).await?;
    let root = graph_root(&real_git_graph("empty segment root")?)?;
    let authority = MemoryStore::default();
    let baseline = publish_baseline(database, &authority, empty_repository, 11).await?;
    let error = require_error(
        publish_with_store(
            database.client_mut()?,
            &authority,
            publication_for(
                empty_repository,
                empty_attempt,
                identity(SEGMENT_ID, 11),
                Vec::new(),
                root,
                Some(baseline),
            )?,
        )
        .await,
        "an unavailable ref target must fail before upload",
    )?;
    assert!(matches!(
        error,
        PublicationWorkflowError::RefTargetUnavailable { object_id } if object_id == root
    ));
    assert_eq!(authority.len().await, 1);
    assert_attempt_failed(database.client()?, empty_attempt).await?;
    assert_published_snapshot(database.client()?, empty_repository, baseline, 1).await?;
    Ok(())
}

async fn read_back_failures(database: &mut TestDatabase) -> TestResult {
    for (offset, fault) in [(12_u128, StoreFault::Read), (13, StoreFault::CorruptRead)] {
        let repository_id = identity(REPOSITORY_ID, offset);
        let attempt_id = identity(ATTEMPT_ID, offset);
        seed_repository_as(database.client()?, repository_id).await?;
        let authority = MemoryStore::default();
        let baseline = publish_baseline(database, &authority, repository_id, offset).await?;
        let objects = real_git_graph(&format!("read-back {offset}"))?;
        let root = graph_root(&objects)?;
        let faulty_authority = authority.faulted(fault);
        let error = require_error(
            publish_with_store(
                database.client_mut()?,
                &faulty_authority,
                publication_for(
                    repository_id,
                    attempt_id,
                    identity(SEGMENT_ID, offset),
                    objects,
                    root,
                    Some(baseline),
                )?,
            )
            .await,
            "the configured read-back fault must fail publication",
        )?;
        match fault {
            StoreFault::Read => assert!(matches!(
                error,
                PublicationWorkflowError::Store(ObjectStoreError::NotFound)
            )),
            StoreFault::CorruptRead => {
                assert!(matches!(error, PublicationWorkflowError::ReadBackMismatch));
            }
            StoreFault::None | StoreFault::Create => unreachable!("fault table is fixed"),
        }
        assert_eq!(
            authority.len().await,
            2,
            "uploaded bytes must remain immutable"
        );
        assert!(
            find_published_object(database.client()?, repository_id, root)
                .await?
                .is_none()
        );
        assert_attempt_failed(database.client()?, attempt_id).await?;
        assert_published_snapshot(database.client()?, repository_id, baseline, 1).await?;
    }
    Ok(())
}

async fn absent_root_failure(database: &mut TestDatabase) -> TestResult {
    let absent_root_repository = identity(REPOSITORY_ID, 14);
    let absent_root_attempt = identity(ATTEMPT_ID, 14);
    seed_repository_as(database.client()?, absent_root_repository).await?;
    let authority = MemoryStore::default();
    let baseline = publish_baseline(database, &authority, absent_root_repository, 14).await?;
    let objects = real_git_graph("present graph")?;
    let absent_root = graph_root(&real_git_graph("absent graph")?)?;
    let error = require_error(
        publish_with_store(
            database.client_mut()?,
            &authority,
            publication_for(
                absent_root_repository,
                absent_root_attempt,
                identity(SEGMENT_ID, 14),
                objects,
                absent_root,
                Some(baseline),
            )?,
        )
        .await,
        "a ref target absent from the segment must fail verification",
    )?;
    assert!(matches!(
        error,
        PublicationWorkflowError::RefTargetUnavailable { object_id }
            if object_id == absent_root
    ));
    assert_eq!(authority.len().await, 1);
    assert_attempt_failed(database.client()?, absent_root_attempt).await?;
    assert_published_snapshot(database.client()?, absent_root_repository, baseline, 1).await?;
    Ok(())
}

async fn dangling_graph_failure(database: &mut TestDatabase) -> TestResult {
    let repository_id = identity(REPOSITORY_ID, 15);
    let attempt_id = identity(ATTEMPT_ID, 15);
    seed_repository_as(database.client()?, repository_id).await?;
    let authority = MemoryStore::default();
    let baseline = publish_baseline(database, &authority, repository_id, 15).await?;
    let missing_tree = graph_root(&real_git_graph("missing dependency")?)?;
    let commit_body = format!(
        "tree {missing_tree}\nauthor Forge <forge@example.com> 0 +0000\ncommitter Forge <forge@example.com> 0 +0000\n\ndangling\n"
    )
    .into_bytes();
    let commit = GitObject::new(GitObjectKind::Commit, commit_body)?;
    let root = *commit.id();
    let _error = require_error(
        publish_with_store(
            database.client_mut()?,
            &authority,
            publication_for(
                repository_id,
                attempt_id,
                identity(SEGMENT_ID, 15),
                vec![commit],
                root,
                Some(baseline),
            )?,
        )
        .await,
        "a commit with a missing tree must not publish",
    )?;
    assert_eq!(authority.len().await, 1);
    assert_attempt_failed(database.client()?, attempt_id).await?;
    assert_published_snapshot(database.client()?, repository_id, baseline, 1).await?;
    Ok(())
}

#[test]
fn transactional_failures_preserve_the_published_snapshot() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(transactional_failure_contract())
}

async fn transactional_failure_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(database.client()?).await?;
    let authority = MemoryStore::default();
    let baseline_objects = real_git_graph("baseline")?;
    let baseline_root = graph_root(&baseline_objects)?;
    let receipt = publish_with_store(
        database.client_mut()?,
        &authority,
        publication(baseline_objects, baseline_root)?,
    )
    .await?;
    assert_eq!(receipt.generation(), 1);
    catalog_failure_preserves_snapshot(&mut database, &authority, baseline_root).await?;
    ref_conflict_preserves_snapshot(&mut database, &authority, baseline_root).await?;
    assert_eq!(authority.len().await, 3);
    database.close().await
}

async fn catalog_failure_preserves_snapshot(
    database: &mut TestDatabase,
    authority: &MemoryStore,
    baseline_root: GitObjectId,
) -> TestResult {
    database
        .client()?
        .batch_execute(
            "CREATE FUNCTION reject_object_location() RETURNS trigger LANGUAGE plpgsql AS $$ \
             BEGIN RAISE EXCEPTION 'injected catalog failure'; END $$; \
             CREATE TRIGGER reject_object_location BEFORE INSERT ON object_locations \
             FOR EACH STATEMENT EXECUTE FUNCTION reject_object_location();",
        )
        .await?;
    let catalog_objects = real_git_graph("catalog failure")?;
    let catalog_root = graph_root(&catalog_objects)?;
    let catalog_attempt = identity(ATTEMPT_ID, 20);
    let error = require_error(
        publish_with_store(
            database.client_mut()?,
            authority,
            publication_for(
                REPOSITORY_ID,
                catalog_attempt,
                identity(SEGMENT_ID, 20),
                catalog_objects,
                catalog_root,
                Some(baseline_root),
            )?,
        )
        .await,
        "the injected catalog statement must roll back publication",
    )?;
    assert!(matches!(
        error,
        PublicationWorkflowError::Publication(PublicationError::Database(_))
    ));
    database
        .client()?
        .batch_execute(
            "DROP TRIGGER reject_object_location ON object_locations; \
             DROP FUNCTION reject_object_location();",
        )
        .await?;
    assert_attempt_failed(database.client()?, catalog_attempt).await?;
    assert_published_snapshot(database.client()?, REPOSITORY_ID, baseline_root, 1).await?;
    assert!(
        find_published_object(database.client()?, REPOSITORY_ID, catalog_root)
            .await?
            .is_none()
    );
    Ok(())
}

async fn ref_conflict_preserves_snapshot(
    database: &mut TestDatabase,
    authority: &MemoryStore,
    baseline_root: GitObjectId,
) -> TestResult {
    let conflict_objects = real_git_graph("ref conflict")?;
    let conflict_root = graph_root(&conflict_objects)?;
    let conflict_attempt = identity(ATTEMPT_ID, 21);
    let error = require_error(
        publish_with_store(
            database.client_mut()?,
            authority,
            publication_for(
                REPOSITORY_ID,
                conflict_attempt,
                identity(SEGMENT_ID, 21),
                conflict_objects,
                conflict_root,
                None,
            )?,
        )
        .await,
        "creating an existing ref must lose compare-and-swap",
    )?;
    assert!(matches!(
        error,
        PublicationWorkflowError::Publication(PublicationError::RefConflict)
    ));
    assert_attempt_failed(database.client()?, conflict_attempt).await?;
    assert_published_snapshot(database.client()?, REPOSITORY_ID, baseline_root, 1).await?;
    assert!(
        find_published_object(database.client()?, REPOSITORY_ID, conflict_root)
            .await?
            .is_none()
    );
    Ok(())
}

#[test]
fn cleanup_failure_preserves_the_primary_error() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(cleanup_failure_contract())
}

#[test]
fn external_graph_references_have_a_fixed_query_budget() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(external_reference_budget_contract())
}

async fn external_reference_budget_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(database.client()?).await?;
    let mut tree_body = Vec::new();
    for index in 0..=MAX_EXTERNAL_GRAPH_REFERENCES {
        tree_body.extend_from_slice(format!("100644 file-{index:05}\0").as_bytes());
        let mut object_id = [0; 20];
        object_id[12..].copy_from_slice(&index.to_be_bytes());
        tree_body.extend_from_slice(&object_id);
    }
    let tree = GitObject::new(GitObjectKind::Tree, tree_body)?;
    let commit_body = format!(
        "tree {}\nauthor Forge <forge@example.com> 0 +0000\ncommitter Forge <forge@example.com> 0 +0000\n\nreference budget\n",
        tree.id()
    )
    .into_bytes();
    let commit = GitObject::new(GitObjectKind::Commit, commit_body)?;
    let root = *commit.id();
    let authority = MemoryStore::default();
    let error = require_error(
        publish_with_store(
            database.client_mut()?,
            &authority,
            publication(vec![tree, commit], root)?,
        )
        .await,
        "an excessive external-reference set must fail",
    )?;
    assert!(matches!(
        error,
        PublicationWorkflowError::TooManyExternalGraphReferences { .. }
    ));
    assert_eq!(authority.len().await, 0);
    assert_attempt_failed(database.client()?, ATTEMPT_ID).await?;
    database.close().await
}

async fn cleanup_failure_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(database.client()?).await?;
    database
        .client()?
        .batch_execute(
            "CREATE FUNCTION reject_attempt_failure() RETURNS trigger LANGUAGE plpgsql AS $$ \
             BEGIN RAISE EXCEPTION 'injected cleanup failure'; END $$; \
             CREATE TRIGGER reject_attempt_failure BEFORE UPDATE ON publication_attempts \
             FOR EACH ROW WHEN (NEW.state = 'failed') EXECUTE FUNCTION reject_attempt_failure();",
        )
        .await?;
    let objects = real_git_graph("cleanup failure")?;
    let root = graph_root(&objects)?;
    let error = require_error(
        publish_with_store(
            database.client_mut()?,
            &MemoryStore::failing_create(),
            publication(objects, root)?,
        )
        .await,
        "both upload and terminal cleanup are configured to fail",
    )?;
    match error {
        PublicationWorkflowError::Cleanup { primary, cleanup } => {
            assert!(matches!(
                *primary,
                PublicationWorkflowError::Store(ObjectStoreError::AlreadyExists)
            ));
            assert!(matches!(cleanup, PublicationAttemptError::Database(_)));
        }
        other => return Err(format!("expected a combined cleanup error, got {other}").into()),
    }
    let state: String = database
        .client()?
        .query_one(
            "SELECT state FROM publication_attempts WHERE id = $1",
            &[&ATTEMPT_ID],
        )
        .await?
        .get(0);
    assert_eq!(state, "active");
    assert_published_row_counts(database.client()?, REPOSITORY_ID, 0).await?;

    database.close().await
}

fn publication(objects: Vec<GitObject>, commit_id: GitObjectId) -> TestResult<PublishObjects> {
    publication_for(
        REPOSITORY_ID,
        ATTEMPT_ID,
        SEGMENT_ID,
        objects,
        commit_id,
        None,
    )
}

fn require_error<T>(
    result: Result<T, PublicationWorkflowError>,
    message: &'static str,
) -> TestResult<PublicationWorkflowError> {
    match result {
        Ok(_) => Err(message.into()),
        Err(error) => Ok(error),
    }
}

fn publication_for(
    repository_id: Uuid,
    attempt_id: Uuid,
    segment_id: Uuid,
    objects: Vec<GitObject>,
    new_object_id: GitObjectId,
    expected_object_id: Option<GitObjectId>,
) -> TestResult<PublishObjects> {
    Ok(PublishObjects {
        repository_id,
        attempt_id,
        receipt_actor_id: None,
        segment_id,
        updates: vec![PublishRefUpdate {
            ref_name: GitRefName::new("refs/heads/main".to_owned())?,
            expected_object_id,
            new_object_id: Some(new_object_id),
        }],
        objects,
    })
}

async fn seed_repository(client: &Client) -> TestResult {
    seed_repository_as(client, REPOSITORY_ID).await
}

async fn seed_repository_as(client: &Client, repository_id: Uuid) -> TestResult {
    crate::test_support::insert_test_repository(client, repository_id).await?;
    Ok(())
}

fn identity(base: Uuid, offset: u128) -> Uuid {
    Uuid::from_u128(base.as_u128() + offset)
}

async fn publish_baseline(
    database: &mut TestDatabase,
    authority: &MemoryStore,
    repository_id: Uuid,
    offset: u128,
) -> TestResult<GitObjectId> {
    let objects = real_git_graph(&format!("baseline {offset}"))?;
    let root = graph_root(&objects)?;
    let receipt = publish_with_store(
        database.client_mut()?,
        authority,
        publication_for(
            repository_id,
            identity(ATTEMPT_ID, 100 + offset),
            identity(SEGMENT_ID, 100 + offset),
            objects,
            root,
            None,
        )?,
    )
    .await?;
    assert_eq!(receipt.generation(), 1);
    Ok(root)
}

fn graph_root(objects: &[GitObject]) -> TestResult<GitObjectId> {
    objects
        .last()
        .map(|object| *object.id())
        .ok_or_else(|| "Git graph is empty".into())
}

async fn assert_attempt_absent(client: &Client, attempt_id: Uuid) -> TestResult {
    let count: i64 = client
        .query_one(
            "SELECT count(*) FROM publication_attempts WHERE id = $1",
            &[&attempt_id],
        )
        .await?
        .get(0);
    assert_eq!(count, 0);
    Ok(())
}

async fn assert_attempt_failed(client: &Client, attempt_id: Uuid) -> TestResult {
    let attempt = client
        .query_one(
            "SELECT state, completed_at IS NOT NULL FROM publication_attempts WHERE id = $1",
            &[&attempt_id],
        )
        .await?;
    assert_eq!(attempt.get::<_, String>(0), "failed");
    assert!(attempt.get::<_, bool>(1));
    Ok(())
}

async fn assert_published_snapshot(
    client: &Client,
    repository_id: Uuid,
    object_id: GitObjectId,
    generation: i64,
) -> TestResult {
    assert_published_row_counts(client, repository_id, generation).await?;
    let reference = client
        .query_one(
            "SELECT object_id, generation FROM repository_refs \
             WHERE repository_id = $1 AND name = 'refs/heads/main'",
            &[&repository_id],
        )
        .await?;
    assert_eq!(reference.get::<_, &[u8]>(0), object_id.as_bytes());
    assert_eq!(reference.get::<_, i64>(1), generation);
    Ok(())
}

async fn assert_published_row_counts(
    client: &Client,
    repository_id: Uuid,
    generations: i64,
) -> TestResult {
    let generation_count: i64 = client
        .query_one(
            "SELECT count(*) FROM publication_generations WHERE repository_id = $1",
            &[&repository_id],
        )
        .await?
        .get(0);
    assert_eq!(generation_count, generations);
    let reference_count: i64 = client
        .query_one(
            "SELECT count(*) FROM repository_refs WHERE repository_id = $1",
            &[&repository_id],
        )
        .await?
        .get(0);
    assert_eq!(reference_count, generations.min(1));
    Ok(())
}

async fn assert_graph_readable(
    reader: &ObjectReader,
    client: &Client,
    authority: &MemoryStore,
    repository_id: Uuid,
) -> TestResult {
    for object in real_git_graph("success")? {
        let location = find_published_object(client, repository_id, *object.id())
            .await?
            .ok_or("published object location is missing")?;
        let bytes = reader
            .read_published_from(client, authority, repository_id, *object.id())
            .await?;
        validate_object_payload(*object.id(), object.kind(), location.byte_length(), &bytes)?;
        assert_eq!(bytes.as_ref(), object.data());
    }
    Ok(())
}

fn real_git_graph(label: &str) -> TestResult<Vec<GitObject>> {
    let blob = GitObject::new(GitObjectKind::Blob, format!("{label}\n").into_bytes())?;
    let mut tree_body = b"100644 README.md\0".to_vec();
    tree_body.extend_from_slice(blob.id().as_bytes());
    let tree = GitObject::new(GitObjectKind::Tree, tree_body)?;
    let commit_body = format!(
        "tree {}\nauthor Forge <forge@example.com> 0 +0000\ncommitter Forge <forge@example.com> 0 +0000\n\n{label}\n",
        tree.id(),
    )
    .into_bytes();
    let commit = GitObject::new(GitObjectKind::Commit, commit_body)?;
    Ok(vec![blob, tree, commit])
}
