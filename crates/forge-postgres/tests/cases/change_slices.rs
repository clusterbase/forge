//! Review-slice composition and landing contracts.

use std::{error::Error, num::NonZeroU64};

use forge_core::{
    ActorHandle, ChangeReviewBody, ChangeReviewDecision, ChangeSlice, ChangeSliceKind,
    CollaborationContent, GitObjectId, GitRefName, RepositoryName,
};
use forge_postgres::{
    ChangeSliceLandingProof, CreateChangeCommand, CreateChangeReviewCommand, LandChangeCommand,
    LandChangeError, SetChangeDependenciesCommand, SetChangeSlicesCommand, SetChangeSlicesError,
    create_change, create_change_review, find_change, land_change, migrate,
    set_change_dependencies, set_change_slices,
};
use uuid::Uuid;

use crate::{
    changes::{ACTOR_ID, MOVED_HEAD_COMMIT_ID, publish, seed_repository},
    support::{TestDatabase, assert_accepted_audit_event, assert_rejected_audit_event},
};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

#[test]
fn a_slice_cannot_land_independently() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(slice_landing_rejection_contract())
}

#[test]
fn a_required_slice_blocks_parent_landing_without_current_approval() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(required_slice_approval_contract())
}

#[test]
fn parent_landing_composes_approved_required_and_informational_slices() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(slice_composition_contract())
}

#[test]
fn review_slice_sets_are_idempotent_and_visible() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(slice_set_contract())
}

#[test]
fn a_reviewers_latest_current_decision_controls_required_slice_approval() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(latest_review_decision_contract())
}

#[test]
fn concurrent_slice_updates_cannot_escape_parent_landing_validation() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(concurrent_slice_update_contract())
}

#[test]
fn an_unlanded_slice_dependency_blocks_parent_landing() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(slice_dependency_contract())
}

async fn slice_dependency_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(&mut database).await?;
    publish(
        &mut database,
        3,
        "refs/heads/feature/slice",
        None,
        MOVED_HEAD_COMMIT_ID,
    )
    .await?;
    publish(
        &mut database,
        4,
        "refs/heads/feature/dependency",
        None,
        GitObjectId::from_sha1([4; 20]),
    )
    .await?;
    let owner = ActorHandle::new("alice".to_owned())?;
    let repository = RepositoryName::new("project".to_owned())?;
    let parent = create(&mut database, &owner, &repository, "parent", "change").await?;
    let slice = create(&mut database, &owner, &repository, "slice", "slice").await?;
    let dependency = create(
        &mut database,
        &owner,
        &repository,
        "dependency",
        "dependency",
    )
    .await?;
    link_slice(&database, &parent, &slice, "informational").await?;
    let dependencies = [positive(dependency.number())?];
    set_change_dependencies(
        database.client_mut()?,
        &SetChangeDependenciesCommand {
            grant_actor_id: ACTOR_ID,
            actor_id: ACTOR_ID,
            idempotency_key: Uuid::new_v4(),
            owner: &owner,
            repository: &repository,
            number: positive(slice.number())?,
            dependency_numbers: &dependencies,
        },
    )
    .await?;

    let proofs = [slice_proof(&slice, ChangeSliceKind::Informational)?];
    let result = land_change(
        database.client_mut()?,
        &landing_with_slices(&owner, &repository, &parent, &proofs)?,
    )
    .await;
    assert!(matches!(
        result,
        Err(LandChangeError::DependenciesNotLanded)
    ));
    database.close().await
}

async fn concurrent_slice_update_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(&mut database).await?;
    publish(
        &mut database,
        3,
        "refs/heads/feature/slice",
        None,
        MOVED_HEAD_COMMIT_ID,
    )
    .await?;
    let owner = ActorHandle::new("alice".to_owned())?;
    let repository = RepositoryName::new("project".to_owned())?;
    let parent = create(&mut database, &owner, &repository, "parent", "change").await?;
    let slice = create(&mut database, &owner, &repository, "slice", "slice").await?;
    let mut landing_client = database.additional_client().await?;
    let start = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let transaction = database.client_mut()?.transaction().await?;
    transaction
        .execute(
            "SELECT id FROM repositories WHERE id = $1 FOR UPDATE",
            &[&parent.repository_id()],
        )
        .await?;
    transaction
        .execute(
            "INSERT INTO change_slices \
             (repository_id, parent_change_id, slice_change_id, kind) \
             VALUES ($1, $2, $3, 'informational')",
            &[
                &parent.repository_id(),
                &parent.change_id(),
                &slice.change_id(),
            ],
        )
        .await?;
    let landing_start = std::sync::Arc::clone(&start);
    let landing = tokio::spawn(async move {
        let command = landing(&owner, &repository, &parent)?;
        landing_start.wait().await;
        Ok::<_, Box<dyn Error + Send + Sync>>(land_change(&mut landing_client, &command).await)
    });
    start.wait().await;
    for _ in 0..10_000 {
        tokio::task::yield_now().await;
    }
    assert!(
        !landing.is_finished(),
        "landing must wait for the slice update"
    );
    transaction.commit().await?;
    assert!(matches!(landing.await??, Err(LandChangeError::StaleSlices)));
    database.close().await
}

async fn latest_review_decision_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(&mut database).await?;
    publish(
        &mut database,
        3,
        "refs/heads/feature/slice",
        None,
        MOVED_HEAD_COMMIT_ID,
    )
    .await?;
    let owner = ActorHandle::new("alice".to_owned())?;
    let repository = RepositoryName::new("project".to_owned())?;
    let parent = create(&mut database, &owner, &repository, "parent", "change").await?;
    let slice = create(&mut database, &owner, &repository, "slice", "slice").await?;
    link_slice(&database, &parent, &slice, "required").await?;
    let reviewer_id = database
        .client()?
        .query_one("SELECT id FROM actors WHERE handle = 'reader'", &[])
        .await?
        .try_get(0)?;
    let review = ReviewTarget {
        owner: &owner,
        repository: &repository,
        slice: &slice,
        reviewer_id,
    };
    review_slice(&mut database, &review, ChangeReviewDecision::Approve, None).await?;
    let feedback = ChangeReviewBody::new("Please revise this slice".to_owned())?;
    review_slice(
        &mut database,
        &review,
        ChangeReviewDecision::RequestChanges,
        Some(&feedback),
    )
    .await?;
    let comment = ChangeReviewBody::new("Additional context".to_owned())?;
    review_slice(
        &mut database,
        &review,
        ChangeReviewDecision::Comment,
        Some(&comment),
    )
    .await?;
    let proofs = [slice_proof(&slice, ChangeSliceKind::Required)?];
    let blocked = land_change(
        database.client_mut()?,
        &landing_with_slices(&owner, &repository, &parent, &proofs)?,
    )
    .await;
    assert!(matches!(
        blocked,
        Err(LandChangeError::RequiredSlicesNotApproved)
    ));
    review_slice(&mut database, &review, ChangeReviewDecision::Approve, None).await?;
    land_change(
        database.client_mut()?,
        &landing_with_slices(&owner, &repository, &parent, &proofs)?,
    )
    .await?;
    database.close().await
}

async fn slice_set_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(&mut database).await?;
    publish_slice_refs(&mut database).await?;
    let owner = ActorHandle::new("alice".to_owned())?;
    let repository = RepositoryName::new("project".to_owned())?;
    let parent = create(&mut database, &owner, &repository, "parent", "change").await?;
    let required = create(&mut database, &owner, &repository, "required", "slice").await?;
    let informational = create(&mut database, &owner, &repository, "info", "info").await?;
    let key = Uuid::new_v4();
    let requested = [
        ChangeSlice::new(
            positive(informational.number())?,
            ChangeSliceKind::Informational,
        ),
        ChangeSlice::new(positive(required.number())?, ChangeSliceKind::Required),
    ];
    let command = SetChangeSlicesCommand {
        grant_actor_id: ACTOR_ID,
        actor_id: ACTOR_ID,
        idempotency_key: key,
        owner: &owner,
        repository: &repository,
        parent_number: positive(parent.number())?,
        slices: &requested,
    };
    let result = set_change_slices(database.client_mut()?, &command).await?;
    assert_accepted_audit_event(database.client()?, "change.slices.set").await?;
    let expected = [
        ChangeSlice::new(positive(required.number())?, ChangeSliceKind::Required),
        ChangeSlice::new(
            positive(informational.number())?,
            ChangeSliceKind::Informational,
        ),
    ];
    assert_eq!(result.slices(), expected);
    assert_eq!(
        set_change_slices(database.client_mut()?, &command).await?,
        result
    );
    assert_slice_visibility(
        &database,
        &owner,
        &repository,
        &parent,
        &required,
        &expected,
    )
    .await?;
    prove_slice_relationship_failures(
        &mut database,
        &owner,
        &repository,
        &required,
        &informational,
    )
    .await?;
    assert!(matches!(
        set_change_slices(
            database.client_mut()?,
            &SetChangeSlicesCommand {
                slices: &[],
                ..command
            }
        )
        .await,
        Err(SetChangeSlicesError::IdempotencyConflict)
    ));
    assert_rejected_audit_event(
        database.client()?,
        "change.slices.set",
        "idempotency_conflict",
    )
    .await?;
    database.close().await
}

async fn slice_composition_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(&mut database).await?;
    publish_slice_refs(&mut database).await?;
    let owner = ActorHandle::new("alice".to_owned())?;
    let repository = RepositoryName::new("project".to_owned())?;
    let parent = create(&mut database, &owner, &repository, "parent", "change").await?;
    let required = create(&mut database, &owner, &repository, "required", "slice").await?;
    let informational = create(&mut database, &owner, &repository, "info", "info").await?;
    link_slice(&database, &parent, &required, "required").await?;
    link_slice(&database, &parent, &informational, "informational").await?;
    database
        .client()?
        .execute(
            "INSERT INTO change_issue_links (change_id, issue_id, relation) \
             SELECT $1, id, 'closes' FROM issues \
             WHERE repository_id = $2 AND number = 2",
            &[&required.change_id(), &required.repository_id()],
        )
        .await?;
    let reviewer_id = database
        .client()?
        .query_one("SELECT id FROM actors WHERE handle = 'reader'", &[])
        .await?
        .try_get(0)?;
    review_slice(
        &mut database,
        &ReviewTarget {
            owner: &owner,
            repository: &repository,
            slice: &required,
            reviewer_id,
        },
        ChangeReviewDecision::Approve,
        None,
    )
    .await?;

    let proofs = [
        slice_proof(&required, ChangeSliceKind::Required)?,
        slice_proof(&informational, ChangeSliceKind::Informational)?,
    ];
    land_change(
        database.client_mut()?,
        &landing_with_slices(&owner, &repository, &parent, &proofs)?,
    )
    .await?;
    assert_composed_landing(
        &database,
        &[
            parent.change_id(),
            required.change_id(),
            informational.change_id(),
        ],
        parent.repository_id(),
    )
    .await?;
    database.close().await
}

async fn publish_slice_refs(database: &mut TestDatabase) -> TestResult {
    publish(
        database,
        3,
        "refs/heads/feature/slice",
        None,
        MOVED_HEAD_COMMIT_ID,
    )
    .await?;
    publish(
        database,
        4,
        "refs/heads/feature/info",
        None,
        GitObjectId::from_sha1([4; 20]),
    )
    .await?;
    Ok(())
}

async fn required_slice_approval_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(&mut database).await?;
    publish(
        &mut database,
        3,
        "refs/heads/feature/slice",
        None,
        MOVED_HEAD_COMMIT_ID,
    )
    .await?;
    let owner = ActorHandle::new("alice".to_owned())?;
    let repository = RepositoryName::new("project".to_owned())?;
    let parent = create(&mut database, &owner, &repository, "parent", "change").await?;
    let slice = create(&mut database, &owner, &repository, "slice", "slice").await?;
    database
        .client()?
        .execute(
            "INSERT INTO change_slices \
             (repository_id, parent_change_id, slice_change_id, kind) \
             VALUES ($1, $2, $3, 'required')",
            &[
                &parent.repository_id(),
                &parent.change_id(),
                &slice.change_id(),
            ],
        )
        .await?;

    let proofs = [slice_proof(&slice, ChangeSliceKind::Required)?];
    let result = land_change(
        database.client_mut()?,
        &landing_with_slices(&owner, &repository, &parent, &proofs)?,
    )
    .await;
    assert!(
        result.is_err(),
        "an unapproved required slice must block its parent"
    );
    database.close().await
}

async fn slice_landing_rejection_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(&mut database).await?;
    publish(
        &mut database,
        3,
        "refs/heads/feature/slice",
        None,
        MOVED_HEAD_COMMIT_ID,
    )
    .await?;
    let owner = ActorHandle::new("alice".to_owned())?;
    let repository = RepositoryName::new("project".to_owned())?;
    let parent = create(&mut database, &owner, &repository, "parent", "change").await?;
    let slice = create(&mut database, &owner, &repository, "slice", "slice").await?;
    database
        .client()?
        .execute(
            "INSERT INTO change_slices \
             (repository_id, parent_change_id, slice_change_id, kind) \
             VALUES ($1, $2, $3, 'required')",
            &[
                &parent.repository_id(),
                &parent.change_id(),
                &slice.change_id(),
            ],
        )
        .await?;

    let result = land_change(
        database.client_mut()?,
        &landing(&owner, &repository, &slice)?,
    )
    .await;
    assert!(result.is_err(), "a slice must not land independently");
    database.close().await
}

async fn create(
    database: &mut TestDatabase,
    owner: &ActorHandle,
    repository: &RepositoryName,
    title: &str,
    branch: &str,
) -> TestResult<forge_postgres::ChangeRecord> {
    let content = CollaborationContent::change(title.to_owned(), String::new())?;
    let head = GitRefName::new(format!("refs/heads/feature/{branch}"))?;
    Ok(create_change(
        database.client_mut()?,
        &CreateChangeCommand {
            grant_actor_id: ACTOR_ID,
            actor_id: ACTOR_ID,
            idempotency_key: Uuid::new_v4(),
            owner,
            repository,
            content: &content,
            base_ref_name: None,
            head_ref_name: &head,
            issue_links: &[],
        },
    )
    .await?)
}

async fn prove_slice_relationship_failures(
    database: &mut TestDatabase,
    owner: &ActorHandle,
    repository: &RepositoryName,
    required: &forge_postgres::ChangeRecord,
    informational: &forge_postgres::ChangeRecord,
) -> TestResult {
    let nested = [ChangeSlice::new(
        positive(informational.number())?,
        ChangeSliceKind::Informational,
    )];
    let nested_result = set_change_slices(
        database.client_mut()?,
        &SetChangeSlicesCommand {
            grant_actor_id: ACTOR_ID,
            actor_id: ACTOR_ID,
            idempotency_key: Uuid::new_v4(),
            owner,
            repository,
            parent_number: positive(required.number())?,
            slices: &nested,
        },
    )
    .await;
    assert!(matches!(
        nested_result,
        Err(SetChangeSlicesError::NestedSlice)
    ));
    let other_parent = create(database, owner, repository, "other parent", "change").await?;
    let assigned = [ChangeSlice::new(
        positive(required.number())?,
        ChangeSliceKind::Required,
    )];
    let assigned_result = set_change_slices(
        database.client_mut()?,
        &SetChangeSlicesCommand {
            grant_actor_id: ACTOR_ID,
            actor_id: ACTOR_ID,
            idempotency_key: Uuid::new_v4(),
            owner,
            repository,
            parent_number: positive(other_parent.number())?,
            slices: &assigned,
        },
    )
    .await;
    assert!(matches!(
        assigned_result,
        Err(SetChangeSlicesError::AlreadyAssigned)
    ));
    Ok(())
}

async fn assert_slice_visibility(
    database: &TestDatabase,
    owner: &ActorHandle,
    repository: &RepositoryName,
    parent: &forge_postgres::ChangeRecord,
    required: &forge_postgres::ChangeRecord,
    expected: &[ChangeSlice],
) -> TestResult {
    let found = find_change(
        database.client()?,
        ACTOR_ID,
        owner,
        repository,
        positive(parent.number())?,
    )
    .await?;
    assert_eq!(found.slices(), expected);
    let found_slice = find_change(
        database.client()?,
        ACTOR_ID,
        owner,
        repository,
        positive(required.number())?,
    )
    .await?;
    let slice_parent = found_slice
        .slice_parent()
        .ok_or("slice omitted its parent")?;
    assert_eq!(slice_parent.number(), positive(parent.number())?);
    assert_eq!(slice_parent.kind(), ChangeSliceKind::Required);
    Ok(())
}

async fn assert_composed_landing(
    database: &TestDatabase,
    change_ids: &[Uuid],
    repository_id: Uuid,
) -> TestResult {
    let states = database
        .client()?
        .query(
            "SELECT change.number, change.state, latest.number \
             FROM changes AS change JOIN LATERAL ( \
               SELECT number FROM change_revisions WHERE change_id = change.id \
               ORDER BY number DESC LIMIT 1 \
             ) AS latest ON TRUE \
             WHERE change.id = ANY($1) ORDER BY change.number",
            &[&change_ids],
        )
        .await?;
    let states = states
        .iter()
        .map(|row| {
            Ok((
                row.try_get::<_, i64>(0)?,
                row.try_get::<_, &str>(1)?,
                row.try_get::<_, i64>(2)?,
            ))
        })
        .collect::<Result<Vec<_>, tokio_postgres::Error>>()?;
    assert_eq!(
        states,
        [(1, "landed", 1), (2, "landed", 1), (3, "landed", 1)]
    );
    let issue = database
        .client()?
        .query_one(
            "SELECT state FROM issues WHERE repository_id = $1 AND number = 2",
            &[&repository_id],
        )
        .await?;
    assert_eq!(issue.try_get::<_, &str>(0)?, "closed");
    Ok(())
}

async fn link_slice(
    database: &TestDatabase,
    parent: &forge_postgres::ChangeRecord,
    slice: &forge_postgres::ChangeRecord,
    kind: &str,
) -> TestResult {
    database
        .client()?
        .execute(
            "INSERT INTO change_slices \
             (repository_id, parent_change_id, slice_change_id, kind) \
             VALUES ($1, $2, $3, $4)",
            &[
                &parent.repository_id(),
                &parent.change_id(),
                &slice.change_id(),
                &kind,
            ],
        )
        .await?;
    Ok(())
}

struct ReviewTarget<'a> {
    owner: &'a ActorHandle,
    repository: &'a RepositoryName,
    slice: &'a forge_postgres::ChangeRecord,
    reviewer_id: Uuid,
}

async fn review_slice(
    database: &mut TestDatabase,
    target: &ReviewTarget<'_>,
    decision: ChangeReviewDecision,
    body: Option<&ChangeReviewBody>,
) -> TestResult {
    create_change_review(
        database.client_mut()?,
        &CreateChangeReviewCommand {
            grant_actor_id: target.reviewer_id,
            actor_id: target.reviewer_id,
            idempotency_key: Uuid::new_v4(),
            owner: target.owner,
            repository: target.repository,
            change_number: positive(target.slice.number())?,
            revision_number: positive(target.slice.revision().number())?,
            decision,
            body,
        },
    )
    .await?;
    Ok(())
}

fn landing<'a>(
    owner: &'a ActorHandle,
    repository: &'a RepositoryName,
    change: &forge_postgres::ChangeRecord,
) -> TestResult<LandChangeCommand<'a>> {
    Ok(LandChangeCommand {
        prepared_merge: None,
        grant_actor_id: ACTOR_ID,
        actor_id: ACTOR_ID,
        idempotency_key: Uuid::new_v4(),
        owner,
        repository,
        number: positive(change.number())?,
        expected_revision_number: positive(change.revision().number())?,
        slices: &[],
    })
}

fn landing_with_slices<'a>(
    owner: &'a ActorHandle,
    repository: &'a RepositoryName,
    change: &forge_postgres::ChangeRecord,
    slices: &'a [ChangeSliceLandingProof],
) -> TestResult<LandChangeCommand<'a>> {
    Ok(LandChangeCommand {
        prepared_merge: None,
        slices,
        ..landing(owner, repository, change)?
    })
}

fn slice_proof(
    change: &forge_postgres::ChangeRecord,
    kind: ChangeSliceKind,
) -> TestResult<ChangeSliceLandingProof> {
    Ok(ChangeSliceLandingProof {
        number: positive(change.number())?,
        revision_number: positive(change.revision().number())?,
        head_commit_id: change.revision().head_commit_id(),
        kind,
    })
}

fn positive(value: u64) -> TestResult<NonZeroU64> {
    NonZeroU64::new(value).ok_or_else(|| "number must be positive".into())
}
