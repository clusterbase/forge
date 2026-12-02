use super::*;

#[test]
fn diverged_change_can_land_without_rewriting_its_reviewed_head() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(contract("land"))
}

#[test]
fn unrelated_merge_rejection_has_a_durable_audit_record() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(contract("conflict"))
}

#[test]
fn target_ref_republication_after_merge_preparation_rejects_landing() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(contract("moved"))
}

async fn contract(scenario: &str) -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_merge_repository(&database).await?;
    let graph = commit_graph()?;
    let fork = GitObject::new(GitObjectKind::Commit, format!(
            "tree {}\nparent {}\nauthor Forge <forge@example.com> 6 +0000\ncommitter Forge <forge@example.com> 6 +0000\n\nfork\n",
            graph.objects[0].id(), graph.base_id).into_bytes())?;
    let fork_id = *fork.id();
    let selected_head = if scenario == "conflict" {
        graph.unrelated_id
    } else {
        graph.head_id
    };
    let mut objects = graph.objects;
    objects.push(fork);
    let authority = MemoryStore::default();
    publish_commit_graph(&mut database, &authority, objects, fork_id, selected_head).await?;
    let owner = ActorHandle::new("alice".to_owned())?;
    let repository = RepositoryName::new("project".to_owned())?;
    let head_ref = GitRefName::new("refs/heads/feature/change".to_owned())?;
    let content = CollaborationContent::change("Diverged change".to_owned(), String::new())?;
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
    let mut command = LandChangeCommand {
        prepared_merge: None,
        grant_actor_id: ACTOR_ID,
        actor_id: ACTOR_ID,
        idempotency_key: Uuid::new_v4(),
        owner: &owner,
        repository: &repository,
        number: NonZeroU64::new(change.number()).ok_or("number")?,
        expected_revision_number: NonZeroU64::new(change.revision().number()).ok_or("revision")?,
        slices: &[],
    };
    let cache = tempfile::tempdir()?;
    let reader = ObjectReader::new(cache.path(), 1_024 * 1_024, 1_024 * 1_024)?;
    crate::change_service::landing_preflight::prove_landing_ancestry(
        database.client()?,
        &authority,
        &reader,
        &change,
        &command,
    )
    .await?;
    if scenario == "conflict" {
        prove_conflict_audit(&database, &authority, &reader, &change, &command).await?;
        return database.close().await;
    }
    prove_storage_failures(&database, &authority, &reader, &change, fork_id).await?;
    let prepared = crate::change_service::merge_objects::prepare(
        database.client()?,
        &authority,
        &reader,
        &change,
    )
    .await?;
    let prepared = prepared.ok_or("diverged change must create a merge commit")?;
    command.prepared_merge = Some(&prepared);
    prove_transaction_rejections(&mut database, &command, fork_id).await?;
    if scenario == "moved" {
        prove_moved_target(&mut database, &authority, &command, fork_id).await?;
        return database.close().await;
    }
    prove_landing(&mut database, &authority, &reader, &command, &change).await?;
    database.close().await
}

async fn assert_unpublished(
    database: &TestDatabase,
    target: forge_core::GitObjectId,
) -> TestResult {
    let row = database
        .client()?
        .query_one(
            "SELECT object_id, (SELECT count(*) FROM change_landings), \
         (SELECT count(*) FROM segments WHERE repository_id = $1) \
         FROM repository_refs WHERE repository_id = $1 AND name = 'refs/heads/main'",
            &[&REPOSITORY_ID],
        )
        .await?;
    assert_eq!(row.try_get::<_, Vec<u8>>(0)?, target.as_bytes());
    assert_eq!(row.try_get::<_, i64>(1)?, 0);
    assert_eq!(row.try_get::<_, i64>(2)?, 1);
    Ok(())
}

async fn prove_transaction_rejections(
    database: &mut TestDatabase,
    command: &LandChangeCommand<'_>,
    target: forge_core::GitObjectId,
) -> TestResult {
    use forge_postgres::{LandChangeError, PublicationError};
    let stale = LandChangeCommand {
        expected_revision_number: NonZeroU64::new(2).ok_or("revision")?,
        ..*command
    };
    assert!(matches!(
        land_change(database.client_mut()?, &stale).await,
        Err(LandChangeError::StaleRevision)
    ));
    assert_unpublished(database, target).await?;
    let prepared = command.prepared_merge.ok_or("prepared merge")?;
    database.client()?.execute(
        "UPDATE publication_attempts SET lease_expires_at = CURRENT_TIMESTAMP - INTERVAL '1 second' WHERE id = $1",
        &[&prepared.attempt_id],
    ).await?;
    assert!(matches!(
        land_change(database.client_mut()?, command).await,
        Err(LandChangeError::Publication(
            PublicationError::AttemptNotActive
        ))
    ));
    assert_unpublished(database, target).await?;
    database.client()?.execute(
        "UPDATE publication_attempts SET lease_expires_at = CURRENT_TIMESTAMP + INTERVAL '5 minutes' WHERE id = $1",
        &[&prepared.attempt_id],
    ).await?;
    Ok(())
}

async fn prove_storage_failures(
    database: &TestDatabase,
    authority: &MemoryStore,
    reader: &ObjectReader,
    change: &forge_postgres::ChangeRecord,
    fork_id: forge_core::GitObjectId,
) -> TestResult {
    // A failed upload or read-back must never publish a ref or object location.
    for fault in [
        StoreFault::Create,
        StoreFault::Read,
        StoreFault::CorruptRead,
    ] {
        let failed = crate::change_service::merge_objects::prepare(
            database.client()?,
            &authority.faulted(fault),
            reader,
            change,
        )
        .await;
        assert!(failed.is_err(), "faulted storage accepted a merge");
        assert_unpublished(database, fork_id).await?;
    }
    Ok(())
}

async fn prove_moved_target(
    database: &mut TestDatabase,
    authority: &MemoryStore,
    command: &LandChangeCommand<'_>,
    fork_id: forge_core::GitObjectId,
) -> TestResult {
    publish_with_store(
        database.client_mut()?,
        authority,
        PublishObjects {
            repository_id: REPOSITORY_ID,
            attempt_id: Uuid::new_v4(),
            receipt_actor_id: None,
            segment_id: Uuid::new_v4(),
            objects: vec![],
            updates: vec![PublishRefUpdate {
                ref_name: GitRefName::new("refs/heads/main".to_owned())?,
                expected_object_id: Some(fork_id),
                new_object_id: Some(fork_id),
            }],
        },
    )
    .await?;
    assert!(matches!(
        land_change(database.client_mut()?, command).await,
        Err(forge_postgres::LandChangeError::StaleRevision)
    ));
    assert_unpublished(database, fork_id).await?;
    Ok(())
}

async fn prove_landing(
    database: &mut TestDatabase,
    authority: &MemoryStore,
    reader: &ObjectReader,
    command: &LandChangeCommand<'_>,
    change: &forge_postgres::ChangeRecord,
) -> TestResult {
    let landing = land_change(database.client_mut()?, command).await?;
    assert_ne!(landing.head_commit_id(), change.revision().head_commit_id());
    let (kind, bytes) = reader
        .read_published_parts_from(
            database.client()?,
            authority,
            REPOSITORY_ID,
            landing.head_commit_id(),
        )
        .await?;
    assert_eq!(kind, GitObjectKind::Commit);
    let commit = forge_objects::parse_commit(&bytes)?;
    assert_eq!(
        commit.parent_ids(),
        &[
            change.revision().base_commit_id(),
            change.revision().head_commit_id()
        ]
    );
    let replay = find_change_landing(database.client()?, command)
        .await?
        .ok_or("replay")?;
    assert_eq!(replay, landing);
    // Landing records keep the reviewed source, even though the target now names a merge.
    let reviewed: Vec<u8> = database
        .client()?
        .query_one(
            "SELECT head_commit_id FROM change_revisions WHERE change_id = $1 AND number = 1",
            &[&change.change_id()],
        )
        .await?
        .try_get(0)?;
    assert_eq!(reviewed, change.revision().head_commit_id().as_bytes());
    Ok(())
}

async fn prove_conflict_audit(
    database: &TestDatabase,
    authority: &MemoryStore,
    reader: &ObjectReader,
    change: &forge_postgres::ChangeRecord,
    command: &LandChangeCommand<'_>,
) -> TestResult {
    let result = crate::change_service::landing_preflight::prepare(
        database.client()?,
        authority,
        reader,
        change,
        command,
    )
    .await;
    assert!(matches!(result, Err(error) if error.code() == Code::FailedPrecondition));
    let count: i64 = database.client()?.query_one(
            "SELECT count(*) FROM repository_audit_events WHERE operation = 'change.land' AND outcome = 'rejected' AND reason = 'merge_conflict'", &[],
        ).await?.try_get(0)?;
    assert_eq!(count, 1);
    assert_unpublished(database, change.revision().base_commit_id()).await?;
    Ok(())
}
