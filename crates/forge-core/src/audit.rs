/// Stable kind of repository mutation represented in audit history.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RepositoryAuditOperation {
    /// A repository was created.
    CreateRepository,
    /// A repository-scoped Git credential was issued.
    IssueGitCredential,
    /// A Git ref publication was attempted.
    PublishRefs,
    /// A complete Git repository was imported.
    ImportRepository,
    /// An issue was created.
    CreateIssue,
    /// An issue comment was created.
    CreateIssueComment,
    /// An issue was explicitly closed.
    CloseIssue,
    /// An issue was explicitly reopened.
    ReopenIssue,
    /// A change was created.
    CreateChange,
    /// A change was explicitly closed.
    CloseChange,
    /// A change was explicitly reopened.
    ReopenChange,
    /// A change's ordered dependencies were replaced.
    SetChangeDependencies,
    /// A change's review slices were replaced.
    SetChangeSlices,
    /// A revision-pinned change review was created.
    CreateChangeReview,
    /// A change was landed.
    LandChange,
    /// A branch protection policy was set or removed.
    SetProtectedRef,
}

impl RepositoryAuditOperation {
    /// Returns the stable persisted operation name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CreateRepository => "repository.create",
            Self::IssueGitCredential => "git.credential.issue",
            Self::PublishRefs => "git.refs.publish",
            Self::ImportRepository => "git.repository.import",
            Self::CreateIssue => "issue.create",
            Self::CreateIssueComment => "issue.comment.create",
            Self::CloseIssue => "issue.close",
            Self::ReopenIssue => "issue.reopen",
            Self::CreateChange => "change.create",
            Self::CloseChange => "change.close",
            Self::ReopenChange => "change.reopen",
            Self::SetChangeDependencies => "change.dependencies.set",
            Self::SetChangeSlices => "change.slices.set",
            Self::CreateChangeReview => "change.review.create",
            Self::LandChange => "change.land",
            Self::SetProtectedRef => "protected.ref.set",
        }
    }

    /// Parses one stable persisted operation name.
    #[must_use]
    pub fn from_persisted(value: &str) -> Option<Self> {
        match value {
            "repository.create" => Some(Self::CreateRepository),
            "git.credential.issue" => Some(Self::IssueGitCredential),
            "git.refs.publish" => Some(Self::PublishRefs),
            "git.repository.import" => Some(Self::ImportRepository),
            "issue.create" => Some(Self::CreateIssue),
            "issue.comment.create" => Some(Self::CreateIssueComment),
            "issue.close" => Some(Self::CloseIssue),
            "issue.reopen" => Some(Self::ReopenIssue),
            "change.create" => Some(Self::CreateChange),
            "change.close" => Some(Self::CloseChange),
            "change.reopen" => Some(Self::ReopenChange),
            "change.dependencies.set" => Some(Self::SetChangeDependencies),
            "change.slices.set" => Some(Self::SetChangeSlices),
            "change.review.create" => Some(Self::CreateChangeReview),
            "change.land" => Some(Self::LandChange),
            "protected.ref.set" => Some(Self::SetProtectedRef),
            _ => None,
        }
    }
}

/// Result of one repository mutation attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RepositoryAuditOutcome {
    /// The mutation committed or idempotently replayed.
    Accepted,
    /// Forge rejected the mutation without changing authoritative state.
    Rejected,
}

impl RepositoryAuditOutcome {
    /// Returns the stable persisted outcome name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Rejected => "rejected",
        }
    }

    /// Parses one stable persisted outcome name.
    #[must_use]
    pub fn from_persisted(value: &str) -> Option<Self> {
        match value {
            "accepted" => Some(Self::Accepted),
            "rejected" => Some(Self::Rejected),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{RepositoryAuditOperation, RepositoryAuditOutcome};

    #[test]
    fn persisted_audit_operations_round_trip() {
        for operation in [
            RepositoryAuditOperation::CreateRepository,
            RepositoryAuditOperation::IssueGitCredential,
            RepositoryAuditOperation::PublishRefs,
            RepositoryAuditOperation::ImportRepository,
            RepositoryAuditOperation::CreateIssue,
            RepositoryAuditOperation::CreateIssueComment,
            RepositoryAuditOperation::CloseIssue,
            RepositoryAuditOperation::ReopenIssue,
            RepositoryAuditOperation::CreateChange,
            RepositoryAuditOperation::CloseChange,
            RepositoryAuditOperation::ReopenChange,
            RepositoryAuditOperation::SetChangeDependencies,
            RepositoryAuditOperation::SetChangeSlices,
            RepositoryAuditOperation::CreateChangeReview,
            RepositoryAuditOperation::LandChange,
            RepositoryAuditOperation::SetProtectedRef,
        ] {
            assert_eq!(
                RepositoryAuditOperation::from_persisted(operation.as_str()),
                Some(operation)
            );
        }
        assert_eq!(RepositoryAuditOperation::from_persisted("unknown"), None);
    }

    #[test]
    fn persisted_audit_outcomes_round_trip() {
        for outcome in [
            RepositoryAuditOutcome::Accepted,
            RepositoryAuditOutcome::Rejected,
        ] {
            assert_eq!(
                RepositoryAuditOutcome::from_persisted(outcome.as_str()),
                Some(outcome)
            );
        }
        assert_eq!(RepositoryAuditOutcome::from_persisted("unknown"), None);
    }
}
