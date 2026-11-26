use super::*;

#[test]
fn complete_import_publishes_once_as_generation_one() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(import_finalization_contract())
}

async fn import_finalization_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_writer(database.client()?).await?;
    start_repository_import(
        database.client_mut()?,
        ACTOR_ID,
        REPOSITORY_ID,
        ATTEMPT_ID,
        SNAPSHOT_CHECKSUM,
    )
    .await?;
    let object_key = import_segment_object_key(REPOSITORY_ID, ATTEMPT_ID, 0);
    protect_publication_upload(database.client()?, REPOSITORY_ID, ATTEMPT_ID, &object_key).await?;
    stage_first_segment(database.client_mut()?, &segment_fixture(object_key)).await?;
    assert!(matches!(
        seal_repository_import(
            database.client_mut()?,
            ACTOR_ID,
            REPOSITORY_ID,
            ATTEMPT_ID,
            2,
            1,
        )
        .await,
        Err(RepositoryImportError::IncompleteManifest)
    ));
    let refs = vec![ImportRef {
        name: GitRefName::new("refs/heads/main".to_owned())?,
        object_id: GitObjectId::from_sha1([2; 20]),
    }];
    stage_import_ref_page(
        database.client_mut()?,
        &StageImportRefPage {
            actor_id: ACTOR_ID,
            repository_id: REPOSITORY_ID,
            attempt_id: ATTEMPT_ID,
            position: 0,
            checksum: import_ref_page_checksum(&refs),
            refs: &refs,
        },
    )
    .await?;
    let sealed = seal_repository_import(
        database.client_mut()?,
        ACTOR_ID,
        REPOSITORY_ID,
        ATTEMPT_ID,
        1,
        1,
    )
    .await?;
    assert_eq!(sealed.segments.len(), 1);
    assert_eq!(sealed.objects.len(), 2);
    assert_eq!(sealed.refs, refs);
    assert_eq!(
        publish_repository_import(database.client_mut()?, ACTOR_ID, REPOSITORY_ID, ATTEMPT_ID,)
            .await?,
        1
    );
    assert_eq!(
        publish_repository_import(database.client_mut()?, ACTOR_ID, REPOSITORY_ID, ATTEMPT_ID,)
            .await?,
        1
    );
    assert_import_published(database.client()?).await?;
    database.close().await
}

async fn assert_import_published(client: &tokio_postgres::Client) -> TestResult {
    let counts = client
        .query_one(
            "SELECT (SELECT COUNT(*) FROM publication_generations WHERE repository_id = $1), \
                    (SELECT COUNT(*) FROM segments WHERE repository_id = $1), \
                    (SELECT COUNT(*) FROM object_locations WHERE repository_id = $1), \
                    (SELECT COUNT(*) FROM repository_refs WHERE repository_id = $1)",
            &[&REPOSITORY_ID],
        )
        .await?;
    assert_eq!(counts.try_get::<_, i64>(0)?, 1);
    assert_eq!(counts.try_get::<_, i64>(1)?, 1);
    assert_eq!(counts.try_get::<_, i64>(2)?, 2);
    assert_eq!(counts.try_get::<_, i64>(3)?, 1);
    let audit = client
        .query_one(
            "SELECT operation, outcome, target, idempotency_key \
             FROM repository_audit_events WHERE repository_id = $1",
            &[&REPOSITORY_ID],
        )
        .await?;
    assert_eq!(audit.try_get::<_, &str>(0)?, "git.repository.import");
    assert_eq!(audit.try_get::<_, &str>(1)?, "accepted");
    assert_eq!(audit.try_get::<_, &str>(2)?, "refs");
    assert_eq!(audit.try_get::<_, Uuid>(3)?, ATTEMPT_ID);
    Ok(())
}
