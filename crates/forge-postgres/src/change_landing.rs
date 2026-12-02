use std::num::NonZeroU64;

use forge_core::{
    ActorHandle, ChangeSliceKind, ChangeState, GitObjectId, GitRefName, RepositoryName,
};
use sha2::{Digest as _, Sha256};
use tokio_postgres::{Client, GenericClient, Row, Transaction};
use uuid::Uuid;

use crate::PublishRefUpdate;
use crate::change_revisions::append_change_revisions;

mod audit;
mod review_policy;

pub use audit::{
    record_accepted as record_accepted_change_landing,
    record_rejected as record_rejected_change_landing, rejection_reason,
};
use review_policy::{ensure_protected_ref_reviews, ensure_required_slices_approved};

/// Inputs for one idempotent change landing at an already verified revision.
#[derive(Clone, Copy)]
pub struct LandChangeCommand<'a> {
    /// Verified immutable merge objects, absent for a fast-forward.
    pub prepared_merge: Option<&'a ChangeMergePublication>,
    /// Authenticated actor landing the change.
    pub actor_id: Uuid,
    /// Actor holding the repository grant validated for this request.
    pub grant_actor_id: Uuid,
    /// Caller-generated identity retained across transport retries.
    pub idempotency_key: Uuid,
    /// Canonical repository owner.
    pub owner: &'a ActorHandle,
    /// Repository name within the owner.
    pub repository: &'a RepositoryName,
    /// Repository-local change number.
    pub number: NonZeroU64,
    /// Exact revision whose ancestry the caller verified.
    pub expected_revision_number: NonZeroU64,
    /// Exact current review-slice revisions whose reachability the caller proved.
    pub slices: &'a [ChangeSliceLandingProof],
}

/// A verified merge segment protected by an active publication lease.
#[derive(Debug)]
pub struct ChangeMergePublication {
    /// Active upload attempt owning the immutable segment.
    pub attempt_id: Uuid,
    /// Generated two-parent commit to publish.
    pub commit_id: GitObjectId,
    /// Immutable segment verified before entering the landing transaction.
    pub segment: crate::PublishSegment,
}

/// One exact current review-slice revision verified before parent landing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChangeSliceLandingProof {
    /// Repository-local slice change number.
    pub number: NonZeroU64,
    /// Exact current slice revision number.
    pub revision_number: NonZeroU64,
    /// Exact current slice head reachable from the parent head.
    pub head_commit_id: GitObjectId,
    /// Whether the slice gates parent landing.
    pub kind: ChangeSliceKind,
}

/// Durable result of one change landing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChangeLandingRecord {
    change_id: Uuid,
    repository_id: Uuid,
    number: u64,
    revision_number: u64,
    head_commit_id: GitObjectId,
    generation: i64,
}

impl ChangeLandingRecord {
    /// Returns the durable change identifier.
    #[must_use]
    pub const fn change_id(self) -> Uuid {
        self.change_id
    }

    /// Returns the durable repository identifier.
    #[must_use]
    pub const fn repository_id(self) -> Uuid {
        self.repository_id
    }

    /// Returns the repository-local change number.
    #[must_use]
    pub const fn number(self) -> u64 {
        self.number
    }

    /// Returns the exact landed revision number.
    #[must_use]
    pub const fn revision_number(self) -> u64 {
        self.revision_number
    }

    /// Returns the exact commit published to the default branch.
    #[must_use]
    pub const fn head_commit_id(self) -> GitObjectId {
        self.head_commit_id
    }

    /// Returns the repository generation that published the landing.
    #[must_use]
    pub const fn generation(self) -> i64 {
        self.generation
    }
}

/// Failure to atomically land one change.
#[derive(Debug, thiserror::Error)]
pub enum LandChangeError {
    /// The actor lacks repository write permission.
    #[error("repository write access is required")]
    PermissionDenied,
    /// The requested change does not exist in the repository.
    #[error("change not found")]
    NotFound,
    /// The idempotency key was reused with different input.
    #[error("idempotency key was already used with different input")]
    IdempotencyConflict,
    /// The change is no longer open.
    #[error("change is not open")]
    NotOpen,
    /// One or more declared dependencies have not landed.
    #[error("change dependencies must land first")]
    DependenciesNotLanded,
    /// A review slice composes only when its parent lands.
    #[error("a review slice cannot land independently")]
    SliceCannotLand,
    /// One or more required review slices lack a current unblocked approval.
    #[error("every required review slice must have a current approval")]
    RequiredSlicesNotApproved,
    /// The protected target ref lacks enough current unblocked approvals.
    #[error("protected ref requires more current unblocked approvals")]
    ProtectedRefReviewRequired,
    /// The review-slice set or one of its revisions changed after verification.
    #[error("review-slice composition is stale")]
    StaleSlices,
    /// The change targets a branch other than the repository default.
    #[error("change does not target the repository default branch")]
    NonDefaultBase,
    /// The selected revision or either of its refs moved before landing.
    #[error("change revision is stale")]
    StaleRevision,
    /// A number exceeded the `PostgreSQL` range.
    #[error("change or revision number exceeds the supported range")]
    InvalidNumber,
    /// Stored metadata violates domain invariants.
    #[error("stored change metadata is invalid")]
    InvalidStoredMetadata,
    /// Merge segment metadata or its upload lease is invalid.
    #[error(transparent)]
    Publication(#[from] crate::PublicationError),
    /// `PostgreSQL` rejected the operation.
    #[error(transparent)]
    Database(#[from] tokio_postgres::Error),
}

/// Finds an exact durable landing replay after cheaply rechecking write access.
///
/// # Errors
///
/// Returns an error when write authorization fails, the idempotency key belongs
/// to another command, a number is invalid, stored data is invalid, or
/// `PostgreSQL` rejects the lookup.
pub async fn find_change_landing(
    client: &Client,
    command: &LandChangeCommand<'_>,
) -> Result<Option<ChangeLandingRecord>, LandChangeError> {
    let number = i64::try_from(command.number.get()).map_err(|_| LandChangeError::InvalidNumber)?;
    let expected_revision = i64::try_from(command.expected_revision_number.get())
        .map_err(|_| LandChangeError::InvalidNumber)?;
    let repository = client
        .query_opt(
            "SELECT repository.id FROM repositories AS repository \
             JOIN actor_repository_paths AS owner ON owner.id = repository.owner_actor_id \
             JOIN repository_permissions AS permission \
               ON permission.repository_id = repository.id AND permission.actor_id = $1 \
             WHERE owner.handle = $2 AND repository.name = $3 \
               AND permission.permission = 'write'",
            &[
                &command.grant_actor_id,
                &command.owner.as_str(),
                &command.repository.as_str(),
            ],
        )
        .await?
        .ok_or(LandChangeError::PermissionDenied)?;
    let repository_id = repository.try_get(0)?;
    let replay = replay_landing(
        client,
        command.actor_id,
        command.idempotency_key,
        repository_id,
        number,
        expected_revision,
    )
    .await?;
    if replay.is_some() {
        return Ok(replay);
    }
    let change = client
        .query_opt(
            "SELECT change.id, revision.number, revision.base_ref_name \
             FROM changes AS change \
             JOIN LATERAL (SELECT number, base_ref_name FROM change_revisions \
               WHERE change_id = change.id ORDER BY number DESC LIMIT 1) AS revision ON TRUE \
             WHERE change.repository_id = $1 AND change.number = $2",
            &[&repository_id, &number],
        )
        .await?
        .ok_or(LandChangeError::NotFound)?;
    let change_id = change.try_get(0)?;
    let revision_number = change.try_get(1)?;
    let target_ref_name: String = change.try_get(2)?;
    ensure_not_slice(client, change_id).await?;
    ensure_slice_proofs(client, change_id, command.slices).await?;
    ensure_composed_dependencies_landed(client, change_id).await?;
    ensure_required_slices_approved(client, change_id).await?;
    ensure_protected_ref_reviews(
        client,
        repository_id,
        &target_ref_name,
        change_id,
        revision_number,
    )
    .await?;
    Ok(None)
}

/// Atomically lands one already verified change revision.
///
/// The caller must prove fast-forward ancestry or supply a verified merge segment
/// whose commit preserves the exact base and reviewed head as its parents. This
/// transaction rechecks the revision, ref generations, policy and upload lease
/// before publishing objects and the default ref, closing issues and landing.
///
/// # Errors
///
/// Returns an error when authorization fails, the command conflicts with an
/// earlier attempt, the revision is stale or not default-targeted, stored data
/// is invalid, or `PostgreSQL` rejects the transaction.
pub async fn land_change(
    client: &mut Client,
    command: &LandChangeCommand<'_>,
) -> Result<ChangeLandingRecord, LandChangeError> {
    let result = execute_land_change(client, command).await;
    if let Err(error) = &result
        && let Some(reason) = rejection_reason(error)
    {
        record_rejected_change_landing(client, command, reason).await?;
    }
    result
}

async fn execute_land_change(
    client: &mut Client,
    command: &LandChangeCommand<'_>,
) -> Result<ChangeLandingRecord, LandChangeError> {
    let number = i64::try_from(command.number.get()).map_err(|_| LandChangeError::InvalidNumber)?;
    let expected_revision = i64::try_from(command.expected_revision_number.get())
        .map_err(|_| LandChangeError::InvalidNumber)?;
    let transaction = client.transaction().await?;
    let (repository_id, default_ref_name) = writable_repository(
        &transaction,
        command.grant_actor_id,
        command.owner,
        command.repository,
    )
    .await?;
    crate::idempotency::lock_actor_key(&transaction, command.actor_id, command.idempotency_key)
        .await?;
    if let Some(existing) = replay_landing(
        &transaction,
        command.actor_id,
        command.idempotency_key,
        repository_id,
        number,
        expected_revision,
    )
    .await?
    {
        record_accepted_change_landing(&transaction, repository_id, command).await?;
        transaction.commit().await?;
        return Ok(existing);
    }
    let mut target = landing_target(&transaction, repository_id, number).await?;
    if target.state != ChangeState::Open {
        return Err(LandChangeError::NotOpen);
    }
    if target.revision_number != expected_revision {
        return Err(LandChangeError::StaleRevision);
    }
    if target.base_ref_name != default_ref_name.as_str() {
        return Err(LandChangeError::NonDefaultBase);
    }
    if !target.refs_match_revision() {
        return Err(LandChangeError::StaleRevision);
    }
    ensure_not_slice(&transaction, target.change_id).await?;
    ensure_slice_proofs(&transaction, target.change_id, command.slices).await?;
    ensure_composed_dependencies_landed(&transaction, target.change_id).await?;
    ensure_required_slices_approved(&transaction, target.change_id).await?;
    ensure_protected_ref_reviews(
        &transaction,
        repository_id,
        default_ref_name.as_str(),
        target.change_id,
        target.revision_number,
    )
    .await?;
    mark_slices_landed(&transaction, target.change_id).await?;

    let (attempt_id, generation) = publish_default_ref(
        &transaction,
        repository_id,
        default_ref_name,
        &mut target,
        command.prepared_merge,
    )
    .await?;
    finalize_landing(
        &transaction,
        repository_id,
        attempt_id,
        generation,
        command,
        &target,
    )
    .await?;
    record_accepted_change_landing(&transaction, repository_id, command).await?;
    transaction.commit().await?;
    target.record(repository_id, number, generation)
}

async fn ensure_slice_proofs(
    database: &(impl GenericClient + Sync),
    parent_change_id: Uuid,
    expected: &[ChangeSliceLandingProof],
) -> Result<(), LandChangeError> {
    let rows = database
        .query(
            "SELECT child.number, revision.number, revision.head_commit_id, slice.kind, \
               child.state \
             FROM change_slices AS slice \
             JOIN changes AS child ON child.id = slice.slice_change_id \
             JOIN LATERAL ( \
               SELECT number, head_commit_id FROM change_revisions \
               WHERE change_id = child.id ORDER BY number DESC LIMIT 1 \
             ) AS revision ON TRUE \
             WHERE slice.parent_change_id = $1 ORDER BY child.number",
            &[&parent_change_id],
        )
        .await?;
    if rows.len() != expected.len() {
        return Err(LandChangeError::StaleSlices);
    }
    for (row, proof) in rows.iter().zip(expected) {
        let number = positive_nonzero(row.try_get(0)?)?;
        let revision_number = positive_nonzero(row.try_get(1)?)?;
        let head_commit_id = object_id(row, 2)?;
        let kind = ChangeSliceKind::try_from(row.try_get::<_, &str>(3)?)
            .map_err(|_| LandChangeError::InvalidStoredMetadata)?;
        if row.try_get::<_, &str>(4)? != "open"
            || number != proof.number
            || revision_number != proof.revision_number
            || head_commit_id != proof.head_commit_id
            || kind != proof.kind
        {
            return Err(LandChangeError::StaleSlices);
        }
    }
    Ok(())
}

async fn ensure_not_slice(
    database: &(impl GenericClient + Sync),
    change_id: Uuid,
) -> Result<(), LandChangeError> {
    let is_slice: bool = database
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM change_slices WHERE slice_change_id = $1)",
            &[&change_id],
        )
        .await?
        .try_get(0)?;
    if is_slice {
        return Err(LandChangeError::SliceCannotLand);
    }
    Ok(())
}

async fn mark_slices_landed(
    transaction: &Transaction<'_>,
    parent_change_id: Uuid,
) -> Result<(), LandChangeError> {
    transaction
        .execute(
            "UPDATE changes SET state = 'landed', updated_at = CURRENT_TIMESTAMP \
             WHERE id IN ( \
               SELECT slice_change_id FROM change_slices WHERE parent_change_id = $1 \
             )",
            &[&parent_change_id],
        )
        .await?;
    Ok(())
}

async fn ensure_composed_dependencies_landed(
    database: &(impl GenericClient + Sync),
    parent_change_id: Uuid,
) -> Result<(), LandChangeError> {
    let blocked: bool = database
        .query_one(
            "SELECT EXISTS( \
               SELECT 1 FROM change_dependencies AS edge \
               JOIN changes AS dependency ON dependency.id = edge.dependency_change_id \
               WHERE (edge.change_id = $1 OR edge.change_id IN ( \
                 SELECT slice_change_id FROM change_slices WHERE parent_change_id = $1 \
               )) AND dependency.state <> 'landed' \
             )",
            &[&parent_change_id],
        )
        .await?
        .try_get(0)?;
    if blocked {
        return Err(LandChangeError::DependenciesNotLanded);
    }
    Ok(())
}

struct LandingTarget {
    change_id: Uuid,
    state: ChangeState,
    revision_number: i64,
    base_ref_name: String,
    base_commit_id: GitObjectId,
    base_generation: i64,
    head_commit_id: GitObjectId,
    head_generation: i64,
    current_base_commit_id: Option<GitObjectId>,
    current_base_generation: Option<i64>,
    current_head_commit_id: Option<GitObjectId>,
    current_head_generation: Option<i64>,
}

impl LandingTarget {
    fn refs_match_revision(&self) -> bool {
        self.current_base_commit_id == Some(self.base_commit_id)
            && self.current_base_generation == Some(self.base_generation)
            && self.current_head_commit_id == Some(self.head_commit_id)
            && self.current_head_generation == Some(self.head_generation)
    }

    fn record(
        &self,
        repository_id: Uuid,
        number: i64,
        generation: i64,
    ) -> Result<ChangeLandingRecord, LandChangeError> {
        Ok(ChangeLandingRecord {
            change_id: self.change_id,
            repository_id,
            number: positive_u64(number)?,
            revision_number: positive_u64(self.revision_number)?,
            head_commit_id: self.head_commit_id,
            generation,
        })
    }
}

async fn publish_default_ref(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    default_ref_name: GitRefName,
    target: &mut LandingTarget,
    prepared_merge: Option<&ChangeMergePublication>,
) -> Result<(Uuid, i64), LandChangeError> {
    let attempt_id = Uuid::new_v4();
    let generation = next_generation(transaction, repository_id).await?;
    let attempt_id = if let Some(merge) = prepared_merge {
        crate::publication::catalog_landing_segment(
            transaction,
            repository_id,
            merge.attempt_id,
            &merge.segment,
            generation,
        )
        .await?;
        target.head_commit_id = merge.commit_id;
        merge.attempt_id
    } else {
        record_landing_publication(transaction, repository_id, attempt_id, generation, target)
            .await?;
        attempt_id
    };
    let update = PublishRefUpdate {
        ref_name: default_ref_name,
        expected_object_id: Some(target.base_commit_id),
        new_object_id: Some(target.head_commit_id),
    };
    let updated = transaction
        .execute(
            "UPDATE repository_refs SET object_id = $3, generation = $4, \
             updated_at = CURRENT_TIMESTAMP \
             WHERE repository_id = $1 AND name = $2 AND object_id = $5 \
               AND generation = $6",
            &[
                &repository_id,
                &update.ref_name.as_str(),
                &target.head_commit_id.as_bytes().as_slice(),
                &generation,
                &target.base_commit_id.as_bytes().as_slice(),
                &target.base_generation,
            ],
        )
        .await?;
    if updated != 1 {
        return Err(LandChangeError::StaleRevision);
    }
    append_change_revisions(
        transaction,
        repository_id,
        &[update],
        Some(target.change_id),
    )
    .await?;
    Ok((attempt_id, generation))
}

async fn finalize_landing(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    attempt_id: Uuid,
    generation: i64,
    command: &LandChangeCommand<'_>,
    target: &LandingTarget,
) -> Result<(), LandChangeError> {
    transaction
        .execute(
            "UPDATE issues SET state = 'closed', updated_at = CURRENT_TIMESTAMP \
             WHERE state = 'open' AND id IN (\
               SELECT issue_id FROM change_issue_links \
               WHERE relation = 'closes' AND (change_id = $1 OR change_id IN (\
                 SELECT slice_change_id FROM change_slices WHERE parent_change_id = $1\
               ))\
             )",
            &[&target.change_id],
        )
        .await?;
    transaction
        .execute(
            "UPDATE changes SET state = 'landed', updated_at = CURRENT_TIMESTAMP \
             WHERE id = $1",
            &[&target.change_id],
        )
        .await?;
    transaction
        .execute(
            "INSERT INTO change_landings \
             (change_id, repository_id, revision_number, actor_id, idempotency_key, \
              publication_attempt_id, generation, commit_id) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
            &[
                &target.change_id,
                &repository_id,
                &target.revision_number,
                &command.actor_id,
                &command.idempotency_key,
                &attempt_id,
                &generation,
                &target.head_commit_id.as_bytes().as_slice(),
            ],
        )
        .await?;
    Ok(())
}

async fn writable_repository(
    transaction: &Transaction<'_>,
    actor_id: Uuid,
    owner: &ActorHandle,
    repository: &RepositoryName,
) -> Result<(Uuid, GitRefName), LandChangeError> {
    let row = transaction
        .query_opt(
            "SELECT repository.id, repository.default_ref_name \
             FROM repositories AS repository \
             JOIN actor_repository_paths AS owner ON owner.id = repository.owner_actor_id \
             JOIN repository_permissions AS permission \
               ON permission.repository_id = repository.id AND permission.actor_id = $1 \
             WHERE owner.handle = $2 AND repository.name = $3 \
               AND permission.permission = 'write' \
             FOR UPDATE OF repository",
            &[&actor_id, &owner.as_str(), &repository.as_str()],
        )
        .await?
        .ok_or(LandChangeError::PermissionDenied)?;
    let default_ref_name =
        GitRefName::new(row.try_get(1)?).map_err(|_| LandChangeError::InvalidStoredMetadata)?;
    Ok((row.try_get(0)?, default_ref_name))
}

async fn replay_landing(
    database: &(impl GenericClient + Sync),
    actor_id: Uuid,
    idempotency_key: Uuid,
    repository_id: Uuid,
    number: i64,
    expected_revision: i64,
) -> Result<Option<ChangeLandingRecord>, LandChangeError> {
    let row = database
        .query_opt(
            "SELECT landing.change_id, landing.repository_id, change.number, \
               landing.revision_number, landing.commit_id, landing.generation \
             FROM change_landings AS landing \
             JOIN changes AS change ON change.id = landing.change_id \
             WHERE landing.actor_id = $1 AND landing.idempotency_key = $2",
            &[&actor_id, &idempotency_key],
        )
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    if row.try_get::<_, Uuid>(1)? != repository_id
        || row.try_get::<_, i64>(2)? != number
        || row.try_get::<_, i64>(3)? != expected_revision
    {
        return Err(LandChangeError::IdempotencyConflict);
    }
    Ok(Some(decode_record(&row)?))
}

async fn landing_target(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    number: i64,
) -> Result<LandingTarget, LandChangeError> {
    let row = transaction
        .query_opt(
            "SELECT change.id, change.state, revision.number, revision.base_ref_name, \
               revision.base_commit_id, revision.base_generation, revision.head_commit_id, \
               revision.head_generation, base.object_id, base.generation, \
               head.object_id, head.generation \
             FROM changes AS change \
             JOIN LATERAL (\
               SELECT candidate.* FROM change_revisions AS candidate \
               WHERE candidate.change_id = change.id \
               ORDER BY candidate.number DESC LIMIT 1\
             ) AS revision ON TRUE \
             LEFT JOIN repository_refs AS base \
               ON base.repository_id = change.repository_id \
              AND base.name = revision.base_ref_name \
             LEFT JOIN repository_refs AS head \
               ON head.repository_id = change.repository_id \
              AND head.name = revision.head_ref_name \
             WHERE change.repository_id = $1 AND change.number = $2 \
             FOR UPDATE OF change",
            &[&repository_id, &number],
        )
        .await?
        .ok_or(LandChangeError::NotFound)?;
    Ok(LandingTarget {
        change_id: row.try_get(0)?,
        state: ChangeState::try_from(row.try_get::<_, &str>(1)?)
            .map_err(|_| LandChangeError::InvalidStoredMetadata)?,
        revision_number: row.try_get(2)?,
        base_ref_name: row.try_get(3)?,
        base_commit_id: object_id(&row, 4)?,
        base_generation: row.try_get(5)?,
        head_commit_id: object_id(&row, 6)?,
        head_generation: row.try_get(7)?,
        current_base_commit_id: optional_object_id(&row, 8)?,
        current_base_generation: row.try_get(9)?,
        current_head_commit_id: optional_object_id(&row, 10)?,
        current_head_generation: row.try_get(11)?,
    })
}

async fn next_generation(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
) -> Result<i64, LandChangeError> {
    Ok(transaction
        .query_one(
            "SELECT COALESCE(MAX(generation), 0) + 1 \
             FROM publication_generations WHERE repository_id = $1",
            &[&repository_id],
        )
        .await?
        .try_get(0)?)
}

async fn record_landing_publication(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    attempt_id: Uuid,
    generation: i64,
    target: &LandingTarget,
) -> Result<(), LandChangeError> {
    let mut hasher = Sha256::new();
    hasher.update(b"forge-change-landing-v1\0");
    hasher.update(repository_id.as_bytes());
    hasher.update(target.change_id.as_bytes());
    hasher.update(target.revision_number.to_be_bytes());
    hasher.update(target.base_commit_id.as_bytes());
    hasher.update(target.head_commit_id.as_bytes());
    let checksum: [u8; 32] = hasher.finalize().into();
    let prefix = format!("repositories/{repository_id}/landings/{attempt_id}/");
    transaction
        .execute(
            "INSERT INTO publication_attempts \
             (id, repository_id, state, upload_key_prefix, command_checksum, completed_at) \
             VALUES ($1, $2, 'published', $3, $4, CURRENT_TIMESTAMP)",
            &[&attempt_id, &repository_id, &prefix, &checksum.as_slice()],
        )
        .await?;
    transaction
        .execute(
            "INSERT INTO publication_generations \
             (repository_id, generation, publication_attempt_id) VALUES ($1, $2, $3)",
            &[&repository_id, &generation, &attempt_id],
        )
        .await?;
    Ok(())
}

fn decode_record(row: &Row) -> Result<ChangeLandingRecord, LandChangeError> {
    Ok(ChangeLandingRecord {
        change_id: row.try_get(0)?,
        repository_id: row.try_get(1)?,
        number: positive_u64(row.try_get(2)?)?,
        revision_number: positive_u64(row.try_get(3)?)?,
        head_commit_id: object_id(row, 4)?,
        generation: row.try_get(5)?,
    })
}

fn object_id(row: &Row, index: usize) -> Result<GitObjectId, LandChangeError> {
    let bytes: &[u8] = row.try_get(index)?;
    let digest = bytes
        .try_into()
        .map_err(|_| LandChangeError::InvalidStoredMetadata)?;
    Ok(GitObjectId::from_sha1(digest))
}

fn optional_object_id(row: &Row, index: usize) -> Result<Option<GitObjectId>, LandChangeError> {
    row.try_get::<_, Option<&[u8]>>(index)?
        .map(|bytes| {
            bytes
                .try_into()
                .map(GitObjectId::from_sha1)
                .map_err(|_| LandChangeError::InvalidStoredMetadata)
        })
        .transpose()
}

fn positive_u64(value: i64) -> Result<u64, LandChangeError> {
    u64::try_from(value)
        .ok()
        .filter(|value| *value > 0)
        .ok_or(LandChangeError::InvalidStoredMetadata)
}

fn positive_nonzero(value: i64) -> Result<NonZeroU64, LandChangeError> {
    NonZeroU64::new(positive_u64(value)?).ok_or(LandChangeError::InvalidStoredMetadata)
}
