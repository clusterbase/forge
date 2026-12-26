//! `PostgreSQL` persistence for Forge's mutable transactional state.

mod actors;
mod audit_history;
mod change_audit;
mod change_dependencies;
mod change_landing;
mod change_listing;
mod change_reviews;
mod change_revisions;
mod change_slices;
mod change_state;
mod changes;
mod idempotency;
mod issue_comments;
mod issues;
mod migrations;
mod object_lookup;
mod organization_namespaces;
mod protected_refs;
mod publication;
mod publication_attempt;
mod publication_audit;
mod publication_receipt;
pub use organization_namespaces::{
    ensure_organization_namespace, organization_git_actor, repository_organization,
};
mod repository_access;
mod repository_events;
mod repository_import;
mod repository_listing;
mod repository_refs;

#[cfg(test)]
use tokio as _;

use tokio_postgres::Client;

pub use actors::{
    ActorRecord, SetActorHandleError, bind_identity_issuer, ensure_publish_actor,
    set_hydra_actor_handle,
};
pub use audit_history::{
    ListRepositoryAuditError, RepositoryAuditEvent, RepositoryAuditPage,
    list_repository_audit_events,
};
pub use change_dependencies::{
    ChangeDependenciesRecord, SetChangeDependenciesCommand, SetChangeDependenciesError,
    set_change_dependencies,
};
pub use change_landing::{
    ChangeLandingRecord, ChangeMergePublication, ChangeSliceLandingProof, LandChangeCommand,
    LandChangeError, find_change_landing, land_change, record_accepted_change_landing,
    record_rejected_change_landing, rejection_reason as change_landing_rejection_reason,
};
pub use change_listing::{ChangeSummaryPage, ChangeSummaryRecord, ListChangesError, list_changes};
pub use change_reviews::{
    ChangeReviewPage, ChangeReviewRecord, CreateChangeReviewCommand, CreateChangeReviewError,
    ListChangeReviewsError, ListChangeReviewsQuery, create_change_review, list_change_reviews,
};
pub use change_slices::{
    ChangeSlicesRecord, SetChangeSlicesCommand, SetChangeSlicesError, set_change_slices,
};
pub use change_state::{
    ChangeStateChangeRecord, SetChangeStateCommand, SetChangeStateError, set_change_state,
};
pub use changes::{
    ChangeRecord, ChangeRevisionRecord, CreateChangeCommand, CreateChangeError, FindChangeError,
    create_change, find_change,
};
pub use issue_comments::{
    CreateIssueCommentCommand, CreateIssueCommentError, IssueCommentPage, IssueCommentRecord,
    ListIssueCommentsError, ListIssueCommentsQuery, create_issue_comment, list_issue_comments,
};
pub use issues::{
    CreateIssueError, FindIssueError, IssueRecord, IssueStateChangeRecord, IssueSummaryRecord,
    ListIssuesError, SetIssueStateCommand, SetIssueStateError, create_issue, find_issue,
    list_issues, set_issue_state,
};
pub use migrations::MigrationError;
pub use object_lookup::{
    ObjectLookupError, PublishedObjectLocation, find_published_object, find_published_object_kinds,
    find_published_objects,
};
pub use protected_refs::{SetProtectedRefCommand, SetProtectedRefError, set_protected_ref};
pub use publication::{
    MAX_OBJECT_KEY_BYTES, ObjectPublication, PublicationError, PublicationReceipt, PublishBatch,
    PublishRefOnlyBatch, PublishRefUpdate, PublishSegment, publish_batch, publish_ref_only_batch,
};
pub use publication_attempt::{
    MAX_PUBLICATION_MAINTENANCE_BATCH, PUBLICATION_LEASE_SECONDS, PublicationAttempt,
    PublicationAttemptError, PublicationAttemptStart, QuarantinedPublicationUpload,
    expire_stale_publication_attempts, fail_publication_attempt, protect_publication_upload,
    quarantine_unpublished_uploads, renew_publication_attempt, start_publication_attempt,
};
pub use publication_audit::{
    record_accepted_publication_replay, record_rejected_publication_attempt,
};
pub use publication_receipt::{
    PublicationReceiptError, PublicationReceiptRecord, PublicationReceiptRef,
    find_publication_receipt,
};
pub use repository_access::{
    CreateRepositoryError, CreatedRepository, RepositoryAuthorization, authorize_actor_repository,
    authorize_repository, create_owned_repository, create_repository, find_hydra_actor,
    find_repository_by_owner_name, issue_git_credential, issue_scoped_git_credential,
};
pub use repository_events::{
    MAX_REPOSITORY_EVENT_BATCH, ReadRepositoryEventsError, RepositoryEventBatch,
    RepositoryEventQuery, read_repository_events,
};
pub use repository_import::{
    IMPORT_ATTEMPT_SECONDS, ImportAttemptState, ImportAttemptStatus, ImportRef,
    ImportRefPageReceipt, ImportSegment, ImportSegmentReceipt, RepositoryImportError,
    SealedImportObject, SealedImportSegment, SealedRepositoryImport, StageImportRefPage,
    StageImportSegment, fail_sealed_repository_import, find_repository_import,
    import_ref_page_checksum, import_segment_object_key, publish_repository_import,
    seal_repository_import, stage_import_ref_page, stage_import_segment, start_repository_import,
};
pub use repository_listing::{
    AccessibleRepository, AccessibleRepositoryPage, RepositoryDefaultHead, RepositoryListCursor,
    RepositoryListingError, find_accessible_repository, list_accessible_repositories,
    list_member_repositories,
};
pub use repository_refs::{
    PublishedBranch, PublishedBranchPage, PublishedRef, PublishedRefSnapshot, RepositoryRefError,
    find_published_ref, find_published_ref_at_generation, list_accessible_published_branches,
    load_published_ref_snapshot,
};

/// Applies every pending Forge schema migration in one transaction.
///
/// # Errors
///
/// Returns the database error that prevented migration. The transaction rolls
/// back all migrations applied by this call.
pub async fn migrate(client: &mut Client) -> Result<(), MigrationError> {
    migrations::apply(client).await
}
