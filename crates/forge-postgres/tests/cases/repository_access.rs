//! Repository authorization integration tests.

use std::{error::Error, num::NonZeroU32};

use crate::support::{TestDatabase, assert_accepted_audit_event, assert_rejected_audit_event};
use forge_core::{ActorHandle, ActorKind, GitRefName, RepositoryName, RepositoryPermission};
use forge_postgres::{
    CreateRepositoryError, authorize_actor_repository, authorize_repository, create_repository,
    find_accessible_repository, find_hydra_actor, issue_git_credential,
    list_accessible_published_branches, list_accessible_repositories, migrate,
};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

pub(super) const REPOSITORY_ID: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0111);
const OTHER_REPOSITORY_ID: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0112);
const ACTOR_ID: Uuid = Uuid::from_u128(0x4000_0000_0000_0000_0000_0000_0000_0111);
const SERVICE_ID: Uuid = Uuid::from_u128(0x4000_0000_0000_0000_0000_0000_0000_0112);
const CREDENTIAL_ID: Uuid = Uuid::from_u128(0x5000_0000_0000_0000_0000_0000_0000_0111);
const SERVICE_CREDENTIAL_ID: Uuid = Uuid::from_u128(0x5000_0000_0000_0000_0000_0000_0000_0112);
const TOKEN_DIGEST: [u8; 32] = [7; 32];
const SERVICE_TOKEN_DIGEST: [u8; 32] = [8; 32];
const SCOPED_TOKEN_DIGEST: [u8; 32] = [9; 32];
const CREATE_KEY: Uuid = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0111);

#[test]
fn repository_authorization_is_current_scoped_and_permissioned() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(repository_authorization_contract())
}

#[test]
fn repository_creation_is_authenticated_atomic_and_idempotent() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(repository_creation_contract())
}

#[test]
fn repository_names_are_unique_within_each_owner() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(repository_identity_contract())
}

#[test]
fn git_credentials_are_bound_to_one_repository() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(repository_credential_scope_contract())
}

#[test]
fn git_credential_issuance_requires_repository_access_and_expires() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(repository_credential_issuance_contract())
}

#[test]
fn repository_discovery_is_permissioned_ordered_and_paginated() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(repository_discovery_contract())
}

#[test]
fn repository_lookup_hides_unreadable_names_and_returns_the_default_head() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(repository_lookup_contract())
}

#[test]
fn branch_discovery_is_permissioned_filtered_ordered_and_paginated() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(branch_discovery_contract())
}

async fn branch_discovery_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    database
        .client()?
        .execute(
            "ALTER TABLE repository_refs ALTER COLUMN name TYPE TEXT COLLATE \"en-x-icu\"",
            &[],
        )
        .await?;
    seed_access(database.client()?).await?;
    seed_default_head(database.client()?).await?;
    database
        .client()?
        .execute(
            "INSERT INTO repository_refs \
             (repository_id, name, object_format, object_id, generation) VALUES \
             ($1, 'refs/heads/A', 'sha1', $2, 1), \
             ($1, 'refs/heads/a', 'sha1', $2, 1), \
             ($1, 'refs/heads/a-b', 'sha1', $2, 1), \
             ($1, 'refs/heads/aa', 'sha1', $2, 1), \
             ($1, 'refs/heads/feature/zeta', 'sha1', $2, 1), \
             ($1, 'refs/heads/alpha', 'sha1', $2, 1), \
             ($1, 'refs/tags/v1', 'sha1', $2, 1)",
            &[&REPOSITORY_ID, &&[0x11_u8; 20][..]],
        )
        .await?;
    let owner = ActorHandle::new("alice".to_owned())?;
    let repository = RepositoryName::new("first".to_owned())?;
    let page_size = NonZeroU32::new(3).ok_or("page size must be nonzero")?;

    assert_branch_pages(database.client()?, &owner, &repository, page_size).await?;
    assert!(
        list_accessible_published_branches(
            database.client()?,
            SERVICE_ID,
            &owner,
            &repository,
            None,
            page_size,
        )
        .await?
        .is_none()
    );
    database.close().await
}

async fn assert_branch_pages(
    client: &tokio_postgres::Client,
    owner: &ActorHandle,
    repository: &RepositoryName,
    page_size: NonZeroU32,
) -> TestResult {
    let first =
        list_accessible_published_branches(client, ACTOR_ID, owner, repository, None, page_size)
            .await?
            .ok_or("readable repository was hidden")?;
    assert_eq!(first.default_ref_name().as_str(), "refs/heads/main");
    assert_eq!(
        first
            .branches()
            .iter()
            .map(|branch| branch.name().as_str())
            .collect::<Vec<_>>(),
        ["refs/heads/A", "refs/heads/a", "refs/heads/a-b"]
    );
    let second = list_accessible_published_branches(
        client,
        ACTOR_ID,
        owner,
        repository,
        first.next_after(),
        page_size,
    )
    .await?
    .ok_or("readable repository was hidden")?;
    assert_eq!(
        second
            .branches()
            .iter()
            .map(|branch| branch.name().as_str())
            .collect::<Vec<_>>(),
        [
            "refs/heads/aa",
            "refs/heads/alpha",
            "refs/heads/feature/zeta"
        ]
    );
    let third = list_accessible_published_branches(
        client,
        ACTOR_ID,
        owner,
        repository,
        second.next_after(),
        page_size,
    )
    .await?
    .ok_or("readable repository was hidden")?;
    assert_eq!(third.branches().len(), 1);
    assert_eq!(third.branches()[0].name().as_str(), "refs/heads/main");
    assert_eq!(
        third.branches()[0].object_id().to_string(),
        "1111111111111111111111111111111111111111"
    );
    assert_eq!(third.branches()[0].generation(), 1);
    assert!(third.next_after().is_none());
    Ok(())
}

async fn repository_lookup_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_access(database.client()?).await?;
    seed_default_head(database.client()?).await?;
    let owner = ActorHandle::new("alice".to_owned())?;
    let name = RepositoryName::new("first".to_owned())?;

    let repository = find_accessible_repository(database.client()?, ACTOR_ID, &owner, &name)
        .await?
        .ok_or("readable repository was hidden")?;
    assert_eq!(repository.repository_id(), REPOSITORY_ID);
    assert_eq!(repository.default_ref_name().as_str(), "refs/heads/main");
    let head = repository
        .default_head()
        .ok_or("default head was omitted")?;
    assert_eq!(
        head.object_id().to_string(),
        "1111111111111111111111111111111111111111"
    );
    assert_eq!(head.generation(), 1);

    assert!(
        find_accessible_repository(database.client()?, SERVICE_ID, &owner, &name)
            .await?
            .is_none()
    );
    database.close().await
}

async fn repository_discovery_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_access(database.client()?).await?;
    database
        .client()?
        .execute(
            "INSERT INTO repository_permissions (repository_id, actor_id, permission) \
             VALUES ($1, $2, 'read')",
            &[&OTHER_REPOSITORY_ID, &ACTOR_ID],
        )
        .await?;

    let first_page = list_accessible_repositories(
        database.client()?,
        ACTOR_ID,
        None,
        NonZeroU32::new(1).ok_or("page size must be nonzero")?,
    )
    .await?;
    assert_eq!(first_page.repositories().len(), 1);
    let first = &first_page.repositories()[0];
    assert_eq!(first.owner().as_str(), "alice");
    assert_eq!(first.name().as_str(), "first");
    assert_eq!(first.permission(), RepositoryPermission::Read);
    assert!(first.default_head().is_none());

    let second_page = list_accessible_repositories(
        database.client()?,
        ACTOR_ID,
        first_page.next_cursor(),
        NonZeroU32::new(1).ok_or("page size must be nonzero")?,
    )
    .await?;
    assert_eq!(second_page.repositories().len(), 1);
    let second = &second_page.repositories()[0];
    assert_eq!(second.owner().as_str(), "cluster-infra");
    assert_eq!(second.name().as_str(), "second");
    assert_eq!(second.permission(), RepositoryPermission::Read);
    assert!(second_page.next_cursor().is_none());

    let service_page = list_accessible_repositories(
        database.client()?,
        SERVICE_ID,
        None,
        NonZeroU32::new(10).ok_or("page size must be nonzero")?,
    )
    .await?;
    assert_eq!(service_page.repositories().len(), 1);
    assert_eq!(service_page.repositories()[0].name().as_str(), "second");
    assert_eq!(
        service_page.repositories()[0].permission(),
        RepositoryPermission::Write
    );

    database.close().await
}

async fn repository_credential_issuance_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_access(database.client()?).await?;
    database
        .client()?
        .execute(
            "UPDATE credentials SET revoked_at = CURRENT_TIMESTAMP WHERE id = $1",
            &[&SERVICE_CREDENTIAL_ID],
        )
        .await?;

    let parent_expiry = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs(),
    )? + 60;
    let expires_at = issue_git_credential(
        database.client_mut()?,
        ACTOR_ID,
        REPOSITORY_ID,
        SCOPED_TOKEN_DIGEST,
        parent_expiry,
    )
    .await?
    .ok_or("authorized actor did not receive a Git credential")?;
    assert_accepted_audit_event(database.client()?, "git.credential.issue").await?;
    assert!(expires_at > 0);
    assert!(
        expires_at <= parent_expiry,
        "Git credential outlived its parent authorization"
    );
    let unrelated_credential_count: i64 = database
        .client()?
        .query_one(
            "SELECT COUNT(*) FROM credentials WHERE id = $1",
            &[&SERVICE_CREDENTIAL_ID],
        )
        .await?
        .try_get(0)?;
    assert_eq!(unrelated_credential_count, 1);
    assert!(
        authorize_repository(
            database.client()?,
            REPOSITORY_ID,
            SCOPED_TOKEN_DIGEST,
            RepositoryPermission::Read,
        )
        .await?
        .is_some()
    );
    assert!(
        issue_git_credential(
            database.client_mut()?,
            ACTOR_ID,
            OTHER_REPOSITORY_ID,
            [10; 32],
            parent_expiry,
        )
        .await?
        .is_none()
    );
    assert_rejected_audit_event(
        database.client()?,
        "git.credential.issue",
        "permission_denied",
    )
    .await?;

    database.close().await
}

async fn repository_credential_scope_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_access(database.client()?).await?;
    database
        .client()?
        .execute(
            "INSERT INTO repository_permissions (repository_id, actor_id, permission) \
             VALUES ($1, $2, 'read')",
            &[&OTHER_REPOSITORY_ID, &ACTOR_ID],
        )
        .await?;
    database
        .client()?
        .execute(
            "INSERT INTO credentials \
             (id, actor_id, repository_id, token_digest, expires_at) \
             VALUES ($1, $2, $3, $4, CURRENT_TIMESTAMP + INTERVAL '5 minutes')",
            &[
                &Uuid::new_v4(),
                &ACTOR_ID,
                &REPOSITORY_ID,
                &SCOPED_TOKEN_DIGEST.as_slice(),
            ],
        )
        .await?;

    assert!(
        authorize_repository(
            database.client()?,
            REPOSITORY_ID,
            SCOPED_TOKEN_DIGEST,
            RepositoryPermission::Read,
        )
        .await?
        .is_some()
    );
    assert!(
        authorize_repository(
            database.client()?,
            OTHER_REPOSITORY_ID,
            SCOPED_TOKEN_DIGEST,
            RepositoryPermission::Read,
        )
        .await?
        .is_none()
    );

    database.close().await
}

async fn repository_identity_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    database
        .client()?
        .execute(
            "INSERT INTO actors (id, kind, handle) VALUES \
             ($1, 'human', 'alice'), ($2, 'service', 'cluster-infra')",
            &[&ACTOR_ID, &SERVICE_ID],
        )
        .await?;
    database
        .client()?
        .execute(
            "INSERT INTO repositories (id, object_format, owner_actor_id, name) VALUES \
             ($1, 'sha1', $2, 'project'), ($3, 'sha1', $4, 'project')",
            &[&REPOSITORY_ID, &ACTOR_ID, &OTHER_REPOSITORY_ID, &SERVICE_ID],
        )
        .await?;
    let duplicate = database
        .client()?
        .execute(
            "INSERT INTO repositories (id, object_format, owner_actor_id, name) \
             VALUES ($1, 'sha1', $2, 'project')",
            &[&Uuid::new_v4(), &ACTOR_ID],
        )
        .await;
    assert!(duplicate.is_err());

    database.close().await
}

async fn repository_creation_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_access(database.client()?).await?;
    let default_ref = GitRefName::new("refs/heads/main".to_owned())?;
    let name = RepositoryName::new("project".to_owned())?;

    let created = create_repository(
        database.client_mut()?,
        ACTOR_ID,
        CREATE_KEY,
        &name,
        &default_ref,
    )
    .await?;
    assert_accepted_audit_event(database.client()?, "repository.create").await?;
    let replayed = create_repository(
        database.client_mut()?,
        ACTOR_ID,
        CREATE_KEY,
        &name,
        &default_ref,
    )
    .await?;
    assert_eq!(replayed, created);
    assert_eq!(created.owner().as_str(), "alice");
    assert_eq!(created.name(), &name);

    let authorization = authorize_actor_repository(
        database.client()?,
        created.repository_id(),
        ACTOR_ID,
        RepositoryPermission::Write,
    )
    .await?;
    assert!(authorization.is_some());

    assert_creation_conflicts(&mut database, &name, &default_ref).await?;
    assert_rejected_audit_event(
        database.client()?,
        "repository.create",
        "idempotency_conflict",
    )
    .await?;

    let counts = database
        .client()?
        .query_one(
            "SELECT \
                (SELECT COUNT(*) FROM repositories), \
                (SELECT COUNT(*) FROM repository_creation_requests)",
            &[],
        )
        .await?;
    assert_eq!(counts.try_get::<_, i64>(0)?, 4);
    assert_eq!(counts.try_get::<_, i64>(1)?, 2);

    database.close().await
}

async fn assert_creation_conflicts(
    database: &mut TestDatabase,
    name: &RepositoryName,
    default_ref: &GitRefName,
) -> TestResult {
    let other_ref = GitRefName::new("refs/heads/trunk".to_owned())?;
    assert!(matches!(
        create_repository(
            database.client_mut()?,
            ACTOR_ID,
            CREATE_KEY,
            name,
            &other_ref,
        )
        .await,
        Err(CreateRepositoryError::IdempotencyConflict)
    ));
    let other_name = RepositoryName::new("other".to_owned())?;
    assert!(matches!(
        create_repository(
            database.client_mut()?,
            ACTOR_ID,
            CREATE_KEY,
            &other_name,
            default_ref,
        )
        .await,
        Err(CreateRepositoryError::IdempotencyConflict)
    ));
    assert!(matches!(
        create_repository(
            database.client_mut()?,
            ACTOR_ID,
            Uuid::new_v4(),
            name,
            default_ref,
        )
        .await,
        Err(CreateRepositoryError::NameConflict)
    ));
    let other_owner = create_repository(
        database.client_mut()?,
        SERVICE_ID,
        Uuid::new_v4(),
        name,
        default_ref,
    )
    .await?;
    assert_eq!(other_owner.owner().as_str(), "cluster-infra");
    assert_eq!(other_owner.name(), name);
    Ok(())
}

async fn repository_authorization_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_access(database.client()?).await?;
    assert_hydra_identity_mapping(database.client()?).await?;
    assert_human_read_access(database.client()?).await?;
    assert_service_write_access(database.client()?).await?;
    assert_expired_credentials_are_rejected(database.client()?).await?;
    assert_revoked_credentials_are_rejected(database.client()?).await?;

    database.close().await
}

async fn assert_hydra_identity_mapping(client: &tokio_postgres::Client) -> TestResult {
    client
        .execute(
            "INSERT INTO hydra_identities (subject, actor_id) VALUES ($1, $2)",
            &[&"cluster-user-0111", &ACTOR_ID],
        )
        .await?;
    let actor_id: Uuid = client
        .query_one(
            "SELECT actor_id FROM hydra_identities WHERE subject = $1",
            &[&"cluster-user-0111"],
        )
        .await?
        .try_get(0)?;
    assert_eq!(actor_id, ACTOR_ID);
    assert_eq!(
        find_hydra_actor(client, "cluster-user-0111").await?,
        Some(ACTOR_ID)
    );
    assert_eq!(find_hydra_actor(client, "unknown").await?, None);
    let authorization =
        authorize_actor_repository(client, REPOSITORY_ID, actor_id, RepositoryPermission::Read)
            .await?
            .ok_or("mapped Hydra actor was not authorized")?;
    assert_eq!(authorization.actor_id(), ACTOR_ID);
    Ok(())
}

async fn assert_human_read_access(client: &tokio_postgres::Client) -> TestResult {
    let authorization = authorize_repository(
        client,
        REPOSITORY_ID,
        TOKEN_DIGEST,
        RepositoryPermission::Read,
    )
    .await?
    .ok_or("valid repository credential was rejected")?;
    assert_eq!(authorization.actor_id(), ACTOR_ID);
    assert_eq!(authorization.actor_kind(), ActorKind::Human);
    assert_eq!(authorization.permission(), RepositoryPermission::Read);
    assert!(
        authorize_repository(
            client,
            REPOSITORY_ID,
            TOKEN_DIGEST,
            RepositoryPermission::Write,
        )
        .await?
        .is_none()
    );
    assert!(
        authorize_repository(
            client,
            OTHER_REPOSITORY_ID,
            TOKEN_DIGEST,
            RepositoryPermission::Read,
        )
        .await?
        .is_none()
    );
    Ok(())
}

async fn assert_service_write_access(client: &tokio_postgres::Client) -> TestResult {
    let service = authorize_repository(
        client,
        OTHER_REPOSITORY_ID,
        SERVICE_TOKEN_DIGEST,
        RepositoryPermission::Write,
    )
    .await?
    .ok_or("valid service write credential was rejected")?;
    assert_eq!(service.actor_id(), SERVICE_ID);
    assert_eq!(service.actor_kind(), ActorKind::Service);
    assert_eq!(service.permission(), RepositoryPermission::Write);
    Ok(())
}

async fn assert_expired_credentials_are_rejected(client: &tokio_postgres::Client) -> TestResult {
    client
        .execute(
            "UPDATE credentials \
             SET issued_at = CURRENT_TIMESTAMP - INTERVAL '10 minutes', \
                 expires_at = CURRENT_TIMESTAMP - INTERVAL '5 minutes' \
             WHERE id = $1",
            &[&SERVICE_CREDENTIAL_ID],
        )
        .await?;
    assert!(
        authorize_repository(
            client,
            OTHER_REPOSITORY_ID,
            SERVICE_TOKEN_DIGEST,
            RepositoryPermission::Read,
        )
        .await?
        .is_none()
    );
    Ok(())
}

async fn assert_revoked_credentials_are_rejected(client: &tokio_postgres::Client) -> TestResult {
    client
        .execute(
            "UPDATE credentials SET revoked_at = CURRENT_TIMESTAMP WHERE id = $1",
            &[&CREDENTIAL_ID],
        )
        .await?;
    assert!(
        authorize_repository(
            client,
            REPOSITORY_ID,
            TOKEN_DIGEST,
            RepositoryPermission::Read,
        )
        .await?
        .is_none()
    );
    Ok(())
}

pub(super) async fn seed_access(client: &tokio_postgres::Client) -> TestResult {
    client
        .execute(
            "INSERT INTO actors (id, kind, handle) \
             VALUES ($1, 'human', 'alice'), ($2, 'service', 'cluster-infra')",
            &[&ACTOR_ID, &SERVICE_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO repositories (id, object_format, owner_actor_id, name) VALUES \
             ($1, 'sha1', $2, 'first'), ($3, 'sha1', $4, 'second')",
            &[&REPOSITORY_ID, &ACTOR_ID, &OTHER_REPOSITORY_ID, &SERVICE_ID],
        )
        .await?;
    client
        .execute(
            "INSERT INTO credentials \
             (id, actor_id, repository_id, token_digest, expires_at) \
             VALUES ($1, $2, $3, $4, CURRENT_TIMESTAMP + INTERVAL '5 minutes'), \
                    ($5, $6, $7, $8, CURRENT_TIMESTAMP + INTERVAL '5 minutes')",
            &[
                &CREDENTIAL_ID,
                &ACTOR_ID,
                &REPOSITORY_ID,
                &TOKEN_DIGEST.as_slice(),
                &SERVICE_CREDENTIAL_ID,
                &SERVICE_ID,
                &OTHER_REPOSITORY_ID,
                &SERVICE_TOKEN_DIGEST.as_slice(),
            ],
        )
        .await?;
    client
        .execute(
            "INSERT INTO repository_permissions (repository_id, actor_id, permission) \
             VALUES ($1, $2, 'read'), ($3, $4, 'write')",
            &[&REPOSITORY_ID, &ACTOR_ID, &OTHER_REPOSITORY_ID, &SERVICE_ID],
        )
        .await?;
    Ok(())
}

pub(super) async fn seed_default_head(client: &tokio_postgres::Client) -> TestResult {
    let attempt_id = Uuid::from_u128(0x2000_0000_0000_0000_0000_0000_0000_0111);
    let segment_id = Uuid::from_u128(0x3000_0000_0000_0000_0000_0000_0000_0111);
    client
        .execute(
            "INSERT INTO publication_attempts \
             (id, repository_id, state, upload_key_prefix, command_checksum, completed_at) \
             VALUES ($1, $2, 'published', 'listing-test/', $3, CURRENT_TIMESTAMP)",
            &[&attempt_id, &REPOSITORY_ID, &&[7_u8; 32][..]],
        )
        .await?;
    client
        .execute(
            "INSERT INTO publication_generations \
             (repository_id, generation, publication_attempt_id) VALUES ($1, 1, $2)",
            &[&REPOSITORY_ID, &attempt_id],
        )
        .await?;
    client
        .execute(
            "INSERT INTO segments \
             (repository_id, id, generation, publication_attempt_id, object_key, \
              format_version, byte_length, checksum) \
             VALUES ($1, $2, 1, $3, 'listing-test/segment', 1, 1, $4)",
            &[&REPOSITORY_ID, &segment_id, &attempt_id, &&[8_u8; 32][..]],
        )
        .await?;
    client
        .execute(
            "INSERT INTO object_locations \
             (repository_id, object_format, object_id, segment_id, byte_offset, \
              byte_length, object_kind) \
             VALUES ($1, 'sha1', $2, $3, 0, 1, 'commit')",
            &[&REPOSITORY_ID, &&[0x11_u8; 20][..], &segment_id],
        )
        .await?;
    client
        .execute(
            "INSERT INTO repository_refs \
             (repository_id, name, object_format, object_id, generation) \
             VALUES ($1, 'refs/heads/main', 'sha1', $2, 1)",
            &[&REPOSITORY_ID, &&[0x11_u8; 20][..]],
        )
        .await?;
    Ok(())
}
