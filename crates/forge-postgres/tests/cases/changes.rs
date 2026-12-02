//! Repository change persistence contracts.

use std::{
    error::Error,
    num::{NonZeroU32, NonZeroU64},
};

use forge_core::{
    ActorHandle, ChangeIssueLink, ChangeIssueRelation, CollaborationContent, GitObjectId,
    GitObjectKind, GitRefName, RepositoryName,
};
use forge_postgres::{
    ChangeRevisionRecord, ChangeSummaryPage, ChangeSummaryRecord, CreateChangeCommand,
    CreateChangeError, FindChangeError, LandChangeCommand, LandChangeError, ListChangesError,
    ObjectPublication, PublishBatch, PublishRefUpdate, PublishSegment, create_change, find_change,
    find_change_landing, land_change, list_changes, migrate, protect_publication_upload,
    publish_batch,
};
use uuid::Uuid;

use crate::support::{TestDatabase, assert_accepted_audit_event, assert_rejected_audit_event};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

pub(super) const ACTOR_ID: Uuid = Uuid::from_u128(0x4000_0000_0000_0000_0000_0000_0000_0311);
pub(super) const READER_ID: Uuid = Uuid::from_u128(0x4000_0000_0000_0000_0000_0000_0000_0312);
const REPOSITORY_ID: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0311);
const EMPTY_REPOSITORY_ID: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0312);
const IDEMPOTENCY_KEY: Uuid = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0311);
const BASE_COMMIT_ID: GitObjectId = GitObjectId::from_sha1([1; 20]);
const HEAD_COMMIT_ID: GitObjectId = GitObjectId::from_sha1([2; 20]);
pub(super) const MOVED_HEAD_COMMIT_ID: GitObjectId = GitObjectId::from_sha1([3; 20]);
const MOVED_BASE_COMMIT_ID: GitObjectId = GitObjectId::from_sha1([4; 20]);
const SECOND_MOVED_HEAD_COMMIT_ID: GitObjectId = GitObjectId::from_sha1([5; 20]);

struct ChangeTestInput {
    owner: ActorHandle,
    repository: RepositoryName,
    head: GitRefName,
    content: CollaborationContent,
    links: [ChangeIssueLink; 2],
}

impl ChangeTestInput {
    const fn command<'a>(
        &'a self,
        idempotency_key: Uuid,
        content: &'a CollaborationContent,
        issue_links: &'a [ChangeIssueLink],
    ) -> CreateChangeCommand<'a> {
        CreateChangeCommand {
            grant_actor_id: ACTOR_ID,
            actor_id: ACTOR_ID,
            idempotency_key,
            owner: &self.owner,
            repository: &self.repository,
            content,
            base_ref_name: None,
            head_ref_name: &self.head,
            issue_links,
        }
    }
}

#[test]
fn change_creation_lookup_and_listing_preserve_authorized_revisions() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(change_creation_contract())
}

#[test]
fn landing_fast_forwards_the_default_ref_and_closes_declared_issues() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(change_landing_contract())
}

async fn change_landing_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(&mut database).await?;
    let input = ChangeTestInput {
        owner: ActorHandle::new("alice".to_owned())?,
        repository: RepositoryName::new("project".to_owned())?,
        head: GitRefName::new("refs/heads/feature/change".to_owned())?,
        content: CollaborationContent::change("Landing change".to_owned(), String::new())?,
        links: [
            ChangeIssueLink::new(
                NonZeroU64::new(1).ok_or("issue number must be positive")?,
                ChangeIssueRelation::Relates,
            ),
            ChangeIssueLink::new(
                NonZeroU64::new(2).ok_or("issue number must be positive")?,
                ChangeIssueRelation::Closes,
            ),
        ],
    };
    let change = create_change(
        database.client_mut()?,
        &CreateChangeCommand {
            actor_id: READER_ID,
            ..input.command(IDEMPOTENCY_KEY, &input.content, &input.links)
        },
    )
    .await?;
    assert_eq!(change.author().as_str(), "reader");
    let landing_key = Uuid::new_v4();
    let landing_command = LandChangeCommand {
        prepared_merge: None,
        grant_actor_id: ACTOR_ID,
        actor_id: READER_ID,
        idempotency_key: landing_key,
        owner: &input.owner,
        repository: &input.repository,
        number: NonZeroU64::new(change.number()).ok_or("change number must be positive")?,
        expected_revision_number: NonZeroU64::new(change.revision().number())
            .ok_or("revision number must be positive")?,
        slices: &[],
    };
    let landing = prove_landing_preflight_and_replay(&mut database, &landing_command).await?;
    assert_accepted_audit_event(database.client()?, "change.land").await?;
    let replayed = land_change(database.client_mut()?, &landing_command).await?;
    assert_eq!(replayed, landing);
    assert!(matches!(
        land_change(
            database.client_mut()?,
            &LandChangeCommand {
                prepared_merge: None,
                expected_revision_number: NonZeroU64::new(2)
                    .ok_or("revision number must be positive")?,
                ..landing_command
            }
        )
        .await,
        Err(LandChangeError::IdempotencyConflict)
    ));
    assert!(matches!(
        land_change(
            database.client_mut()?,
            &LandChangeCommand {
                prepared_merge: None,
                idempotency_key: Uuid::new_v4(),
                ..landing_command
            }
        )
        .await,
        Err(LandChangeError::NotOpen)
    ));
    assert_eq!(landing.generation(), 3);
    assert_landed_state(&database, change.change_id()).await?;
    database.close().await
}

async fn prove_landing_preflight_and_replay(
    database: &mut TestDatabase,
    command: &LandChangeCommand<'_>,
) -> TestResult<forge_postgres::ChangeLandingRecord> {
    let reader_command = LandChangeCommand {
        prepared_merge: None,
        grant_actor_id: READER_ID,
        actor_id: READER_ID,
        ..*command
    };
    assert!(matches!(
        find_change_landing(database.client()?, &reader_command).await,
        Err(LandChangeError::PermissionDenied)
    ));
    assert!(matches!(
        land_change(database.client_mut()?, &reader_command).await,
        Err(LandChangeError::PermissionDenied)
    ));
    assert_rejected_audit_event(database.client()?, "change.land", "permission_denied").await?;
    assert_eq!(
        find_change_landing(database.client()?, command).await?,
        None
    );
    let landing = land_change(database.client_mut()?, command).await?;
    assert_eq!(
        find_change_landing(database.client()?, command).await?,
        Some(landing)
    );
    Ok(landing)
}

async fn assert_landed_state(database: &TestDatabase, change_id: Uuid) -> TestResult {
    let state = database
        .client()?
        .query_one(
            "SELECT change.state, default_ref.object_id, related.state, closing.state \
             FROM changes AS change \
             JOIN repository_refs AS default_ref \
               ON default_ref.repository_id = change.repository_id \
              AND default_ref.name = 'refs/heads/main' \
             JOIN change_issue_links AS related_link \
               ON related_link.change_id = change.id AND related_link.relation = 'relates' \
             JOIN issues AS related ON related.id = related_link.issue_id \
             JOIN change_issue_links AS closing_link \
               ON closing_link.change_id = change.id AND closing_link.relation = 'closes' \
             JOIN issues AS closing ON closing.id = closing_link.issue_id \
             WHERE change.id = $1",
            &[&change_id],
        )
        .await?;
    assert_eq!(state.try_get::<_, &str>(0)?, "landed");
    assert_eq!(state.try_get::<_, &[u8]>(1)?, HEAD_COMMIT_ID.as_bytes());
    assert_eq!(state.try_get::<_, &str>(2)?, "open");
    assert_eq!(state.try_get::<_, &str>(3)?, "closed");
    Ok(())
}

#[test]
fn landing_rejects_a_stale_base_without_partial_mutation() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(stale_landing_contract())
}

async fn stale_landing_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(&mut database).await?;
    let input = ChangeTestInput {
        owner: ActorHandle::new("alice".to_owned())?,
        repository: RepositoryName::new("project".to_owned())?,
        head: GitRefName::new("refs/heads/feature/change".to_owned())?,
        content: CollaborationContent::change("Stale change".to_owned(), String::new())?,
        links: [
            ChangeIssueLink::new(
                NonZeroU64::new(1).ok_or("issue number must be positive")?,
                ChangeIssueRelation::Relates,
            ),
            ChangeIssueLink::new(
                NonZeroU64::new(2).ok_or("issue number must be positive")?,
                ChangeIssueRelation::Closes,
            ),
        ],
    };
    let change = create_change(
        database.client_mut()?,
        &input.command(IDEMPOTENCY_KEY, &input.content, &input.links),
    )
    .await?;
    assert_accepted_audit_event(database.client()?, "change.create").await?;
    assert_accepted_audit_event(database.client()?, "git.refs.publish").await?;
    publish(
        &mut database,
        3,
        "refs/heads/main",
        Some(BASE_COMMIT_ID),
        MOVED_BASE_COMMIT_ID,
    )
    .await?;
    let result = land_change(
        database.client_mut()?,
        &LandChangeCommand {
            prepared_merge: None,
            grant_actor_id: ACTOR_ID,
            actor_id: ACTOR_ID,
            idempotency_key: Uuid::new_v4(),
            owner: &input.owner,
            repository: &input.repository,
            number: NonZeroU64::new(change.number()).ok_or("change number must be positive")?,
            expected_revision_number: NonZeroU64::new(change.revision().number())
                .ok_or("revision number must be positive")?,
            slices: &[],
        },
    )
    .await;
    assert!(matches!(result, Err(LandChangeError::StaleRevision)));
    let state = database
        .client()?
        .query_one(
            "SELECT change.state, closing.state, COUNT(landing.change_id) \
             FROM changes AS change \
             JOIN change_issue_links AS link \
               ON link.change_id = change.id AND link.relation = 'closes' \
             JOIN issues AS closing ON closing.id = link.issue_id \
             LEFT JOIN change_landings AS landing ON landing.change_id = change.id \
             WHERE change.id = $1 GROUP BY change.state, closing.state",
            &[&change.change_id()],
        )
        .await?;
    assert_eq!(state.try_get::<_, &str>(0)?, "open");
    assert_eq!(state.try_get::<_, &str>(1)?, "open");
    assert_eq!(state.try_get::<_, i64>(2)?, 0);
    database.close().await
}

async fn change_creation_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(&mut database).await?;

    let input = ChangeTestInput {
        owner: ActorHandle::new("alice".to_owned())?,
        repository: RepositoryName::new("project".to_owned())?,
        head: GitRefName::new("refs/heads/feature/change".to_owned())?,
        content: CollaborationContent::change("First change".to_owned(), "Details".to_owned())?,
        links: [
            ChangeIssueLink::new(
                NonZeroU64::new(2).ok_or("issue number must be positive")?,
                ChangeIssueRelation::Closes,
            ),
            ChangeIssueLink::new(
                NonZeroU64::new(1).ok_or("issue number must be positive")?,
                ChangeIssueRelation::Relates,
            ),
        ],
    };
    let change = create_change(
        database.client_mut()?,
        &input.command(IDEMPOTENCY_KEY, &input.content, &input.links),
    )
    .await?;

    assert_eq!(change.number(), 1);
    assert_eq!(change.revision().number(), 1);
    assert_eq!(
        change.revision().base_ref_name().as_str(),
        "refs/heads/main"
    );
    assert_eq!(change.revision().base_commit_id(), BASE_COMMIT_ID);
    assert_eq!(change.revision().base_generation(), 1);
    assert_eq!(change.revision().head_ref_name(), &input.head);
    assert_eq!(change.revision().head_commit_id(), HEAD_COMMIT_ID);
    assert_eq!(change.revision().head_generation(), 2);
    assert_eq!(
        change
            .issue_links()
            .iter()
            .map(|link| (link.number().get(), link.relation()))
            .collect::<Vec<_>>(),
        [
            (1, ChangeIssueRelation::Relates),
            (2, ChangeIssueRelation::Closes),
        ]
    );
    let found = find_change(
        database.client()?,
        ACTOR_ID,
        &input.owner,
        &input.repository,
        NonZeroU64::new(1).ok_or("change number must be positive")?,
    )
    .await?;
    assert_eq!(found, change);
    assert!(matches!(
        find_change(
            database.client()?,
            Uuid::new_v4(),
            &input.owner,
            &input.repository,
            NonZeroU64::new(1).ok_or("change number must be positive")?,
        )
        .await,
        Err(FindChangeError::NotFound)
    ));

    prove_replay_and_failures(&mut database, &input, &change).await?;
    prove_listing(&mut database, &input).await?;
    prove_empty_revision_after_head_move(&mut database, &input, &change).await?;
    database.close().await
}

async fn prove_empty_revision_after_head_move(
    database: &mut TestDatabase,
    input: &ChangeTestInput,
    change: &forge_postgres::ChangeRecord,
) -> TestResult {
    publish(
        database,
        8,
        "refs/heads/feature/change",
        Some(SECOND_MOVED_HEAD_COMMIT_ID),
        MOVED_BASE_COMMIT_ID,
    )
    .await?;
    let latest = find_change(
        database.client()?,
        ACTOR_ID,
        &input.owner,
        &input.repository,
        NonZeroU64::new(change.number()).ok_or("change number must be positive")?,
    )
    .await?;
    assert_eq!(latest.revision().number(), 5);
    assert_eq!(latest.revision().base_commit_id(), MOVED_BASE_COMMIT_ID);
    assert_eq!(latest.revision().head_commit_id(), MOVED_BASE_COMMIT_ID);
    Ok(())
}

async fn prove_listing(database: &mut TestDatabase, input: &ChangeTestInput) -> TestResult {
    for title in ["Second change", "Third change"] {
        let content = CollaborationContent::change(title.to_owned(), String::new())?;
        create_change(
            database.client_mut()?,
            &input.command(Uuid::new_v4(), &content, &[]),
        )
        .await?;
    }

    let first = list_page(database, ACTOR_ID, &input.owner, &input.repository, None).await?;
    assert_eq!(
        first
            .changes()
            .iter()
            .map(|change| (change.number(), change.title()))
            .collect::<Vec<_>>(),
        [(3, "Third change"), (2, "Second change")]
    );
    assert_eq!(first.next_before().map(NonZeroU64::get), Some(2));
    let reader_page = list_page(database, READER_ID, &input.owner, &input.repository, None).await?;
    assert_eq!(reader_page, first);

    let empty_repository = RepositoryName::new("empty".to_owned())?;
    let empty = list_page(database, ACTOR_ID, &input.owner, &empty_repository, None).await?;
    assert!(empty.changes().is_empty());
    assert_eq!(empty.next_before(), None);

    let fourth = CollaborationContent::change("Fourth change".to_owned(), String::new())?;
    create_change(
        database.client_mut()?,
        &input.command(Uuid::new_v4(), &fourth, &[]),
    )
    .await?;
    let second = list_page(
        database,
        ACTOR_ID,
        &input.owner,
        &input.repository,
        first.next_before(),
    )
    .await?;
    assert_eq!(
        second
            .changes()
            .iter()
            .map(ChangeSummaryRecord::number)
            .collect::<Vec<_>>(),
        [1]
    );
    assert_eq!(second.next_before(), None);
    assert!(matches!(
        list_changes(
            database.client()?,
            Uuid::new_v4(),
            &input.owner,
            &input.repository,
            NonZeroU32::new(2).ok_or("change list limit must be positive")?,
            None,
        )
        .await,
        Err(ListChangesError::PermissionDenied)
    ));
    Ok(())
}

async fn list_page(
    database: &TestDatabase,
    actor_id: Uuid,
    owner: &ActorHandle,
    repository: &RepositoryName,
    before: Option<NonZeroU64>,
) -> TestResult<ChangeSummaryPage> {
    let limit = NonZeroU32::new(2).ok_or("fixed change-list limit must be positive")?;
    Ok(list_changes(
        database.client()?,
        actor_id,
        owner,
        repository,
        limit,
        before,
    )
    .await?)
}

async fn prove_replay_and_failures(
    database: &mut TestDatabase,
    input: &ChangeTestInput,
    change: &forge_postgres::ChangeRecord,
) -> TestResult {
    prove_automatic_revision_updates(database, input, change).await?;
    database
        .client()?
        .execute(
            "UPDATE repositories SET default_ref_name = 'refs/heads/new-default' WHERE id = $1",
            &[&REPOSITORY_ID],
        )
        .await?;
    let replayed = create_change(
        database.client_mut()?,
        &input.command(IDEMPOTENCY_KEY, &input.content, &input.links),
    )
    .await?;
    assert_eq!(&replayed, change);
    database
        .client()?
        .execute(
            "UPDATE repositories SET default_ref_name = 'refs/heads/main' WHERE id = $1",
            &[&REPOSITORY_ID],
        )
        .await?;

    let changed_content = CollaborationContent::change("Different".to_owned(), String::new())?;
    assert!(matches!(
        create_change(
            database.client_mut()?,
            &input.command(IDEMPOTENCY_KEY, &changed_content, &input.links)
        )
        .await,
        Err(CreateChangeError::IdempotencyConflict)
    ));
    assert_rejected_audit_event(database.client()?, "change.create", "idempotency_conflict")
        .await?;
    let missing_issue = [ChangeIssueLink::new(
        NonZeroU64::new(99).ok_or("issue number must be positive")?,
        ChangeIssueRelation::Relates,
    )];
    assert!(matches!(
        create_change(
            database.client_mut()?,
            &input.command(Uuid::new_v4(), &input.content, &missing_issue)
        )
        .await,
        Err(CreateChangeError::IssueNotFound)
    ));
    let duplicate_issue = [input.links[0], input.links[0]];
    assert!(matches!(
        create_change(
            database.client_mut()?,
            &input.command(Uuid::new_v4(), &input.content, &duplicate_issue)
        )
        .await,
        Err(CreateChangeError::DuplicateIssue)
    ));

    Ok(())
}

async fn prove_automatic_revision_updates(
    database: &mut TestDatabase,
    input: &ChangeTestInput,
    change: &forge_postgres::ChangeRecord,
) -> TestResult {
    publish(
        database,
        3,
        "refs/heads/feature/change",
        Some(HEAD_COMMIT_ID),
        MOVED_HEAD_COMMIT_ID,
    )
    .await?;
    let advanced = latest_revision(database, input, change).await?;
    assert_eq!(advanced.number(), 2);
    assert_eq!(advanced.base_commit_id(), BASE_COMMIT_ID);
    assert_eq!(advanced.base_generation(), 1);
    assert_eq!(advanced.head_commit_id(), MOVED_HEAD_COMMIT_ID);
    assert_eq!(advanced.head_generation(), 3);
    publish(
        database,
        4,
        "refs/heads/unrelated",
        None,
        GitObjectId::from_sha1([9; 20]),
    )
    .await?;
    assert_eq!(latest_revision(database, input, change).await?.number(), 2);
    publish(
        database,
        5,
        "refs/heads/main",
        Some(BASE_COMMIT_ID),
        MOVED_BASE_COMMIT_ID,
    )
    .await?;
    let rebased = latest_revision(database, input, change).await?;
    assert_eq!(rebased.number(), 3);
    assert_eq!(rebased.base_commit_id(), MOVED_BASE_COMMIT_ID);
    assert_eq!(rebased.head_commit_id(), MOVED_HEAD_COMMIT_ID);
    publish(
        database,
        6,
        "refs/heads/feature/change",
        Some(MOVED_HEAD_COMMIT_ID),
        SECOND_MOVED_HEAD_COMMIT_ID,
    )
    .await?;
    let refreshed = latest_revision(database, input, change).await?;
    assert_eq!(refreshed.number(), 4);
    assert_eq!(refreshed.base_commit_id(), MOVED_BASE_COMMIT_ID);
    assert_eq!(refreshed.base_generation(), 5);
    assert_eq!(refreshed.head_commit_id(), SECOND_MOVED_HEAD_COMMIT_ID);
    assert_eq!(refreshed.head_generation(), 6);
    publish(
        database,
        7,
        "refs/heads/feature/change",
        Some(SECOND_MOVED_HEAD_COMMIT_ID),
        SECOND_MOVED_HEAD_COMMIT_ID,
    )
    .await?;
    assert_eq!(latest_revision(database, input, change).await?.number(), 4);
    Ok(())
}

async fn latest_revision(
    database: &TestDatabase,
    input: &ChangeTestInput,
    change: &forge_postgres::ChangeRecord,
) -> TestResult<ChangeRevisionRecord> {
    let number = NonZeroU64::new(change.number()).ok_or("change number must be positive")?;
    Ok(find_change(
        database.client()?,
        ACTOR_ID,
        &input.owner,
        &input.repository,
        number,
    )
    .await?
    .revision()
    .clone())
}

pub(super) async fn seed_repository(database: &mut TestDatabase) -> TestResult {
    database
        .client()?
        .execute(
            "INSERT INTO actors (id, kind, handle) VALUES \
             ($1, 'human', 'alice'), ($2, 'human', 'reader')",
            &[&ACTOR_ID, &READER_ID],
        )
        .await?;
    database
        .client()?
        .execute(
            "INSERT INTO repositories (id, object_format, owner_actor_id, name) \
             VALUES ($1, 'sha1', $3, 'project'), ($2, 'sha1', $3, 'empty')",
            &[&REPOSITORY_ID, &EMPTY_REPOSITORY_ID, &ACTOR_ID],
        )
        .await?;
    database
        .client()?
        .execute(
            "INSERT INTO repository_permissions (repository_id, actor_id, permission) \
             VALUES ($1, $3, 'write'), ($1, $4, 'read'), ($2, $3, 'write')",
            &[&REPOSITORY_ID, &EMPTY_REPOSITORY_ID, &ACTOR_ID, &READER_ID],
        )
        .await?;
    publish(database, 1, "refs/heads/main", None, BASE_COMMIT_ID).await?;
    publish(
        database,
        2,
        "refs/heads/feature/change",
        None,
        HEAD_COMMIT_ID,
    )
    .await?;
    database
        .client()?
        .execute(
            "INSERT INTO issues \
             (id, repository_id, number, author_actor_id, idempotency_key, title, body) VALUES \
             ($1, $3, 1, $4, $5, 'First', ''), \
             ($2, $3, 2, $4, $6, 'Second', '')",
            &[
                &Uuid::new_v4(),
                &Uuid::new_v4(),
                &REPOSITORY_ID,
                &ACTOR_ID,
                &Uuid::new_v4(),
                &Uuid::new_v4(),
            ],
        )
        .await?;
    Ok(())
}

pub(super) async fn publish(
    database: &mut TestDatabase,
    generation: u8,
    ref_name: &str,
    expected_object_id: Option<GitObjectId>,
    commit_id: GitObjectId,
) -> TestResult {
    let attempt_id = Uuid::new_v4();
    let segment_id = Uuid::new_v4();
    let prefix = format!("repositories/{REPOSITORY_ID}/attempts/{attempt_id}/");
    database
        .client()?
        .execute(
            "INSERT INTO publication_attempts \
             (id, repository_id, state, upload_key_prefix, command_checksum, lease_expires_at) \
             VALUES ($1, $2, 'active', $3, decode(repeat('00', 32), 'hex'), \
                     CURRENT_TIMESTAMP + INTERVAL '5 minutes')",
            &[&attempt_id, &REPOSITORY_ID, &prefix],
        )
        .await?;
    let object_key = format!("{prefix}segments/{segment_id}");
    protect_publication_upload(database.client()?, REPOSITORY_ID, attempt_id, &object_key).await?;
    publish_batch(
        database.client_mut()?,
        &PublishBatch {
            repository_id: REPOSITORY_ID,
            attempt_id,
            receipt_actor_id: Some(ACTOR_ID),
            updates: vec![PublishRefUpdate {
                ref_name: GitRefName::new(ref_name.to_owned())?,
                expected_object_id,
                new_object_id: Some(commit_id),
            }],
            segment: PublishSegment {
                id: segment_id,
                object_key,
                format_version: 1,
                byte_length: 1_024,
                checksum: [generation; 32],
                objects: vec![ObjectPublication {
                    id: commit_id,
                    byte_offset: 128,
                    byte_length: 64,
                    kind: GitObjectKind::Commit,
                }],
            },
        },
    )
    .await?;
    Ok(())
}
