use std::num::NonZeroU64;

/// Maximum number of issues linked by one change command.
pub const MAX_CHANGE_ISSUE_LINKS: usize = 100;

/// Maximum number of direct dependencies declared by one change.
pub const MAX_CHANGE_DEPENDENCIES: usize = 100;

/// Maximum number of review slices composed by one parent change.
pub const MAX_CHANGE_SLICES: usize = 100;

/// Maximum number of changes visited while validating a dependency update.
pub const MAX_CHANGE_DEPENDENCY_GRAPH: usize = 4_096;

/// Durable lifecycle state of one repository change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChangeState {
    /// The change may receive revisions and be landed.
    Open,
    /// The change's selected revision landed in its target branch.
    Landed,
    /// The change was closed without landing.
    Closed,
}

/// One review outcome attached to an exact change revision.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChangeReviewDecision {
    /// Leaves feedback without accepting or blocking the revision.
    Comment,
    /// Accepts the exact reviewed revision.
    Approve,
    /// Blocks the exact reviewed revision until follow-up work is reviewed.
    RequestChanges,
}

/// Whether one review slice gates its parent change.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ChangeSliceKind {
    /// The slice must have a current approval before its parent can land.
    Required,
    /// The slice is independently reviewable but does not gate its parent.
    Informational,
}

impl ChangeSliceKind {
    /// Returns the durable protocol spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Required => "required",
            Self::Informational => "informational",
        }
    }
}

impl TryFrom<&str> for ChangeSliceKind {
    type Error = ChangeSliceKindError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "required" => Ok(Self::Required),
            "informational" => Ok(Self::Informational),
            _ => Err(ChangeSliceKindError),
        }
    }
}

/// Failure to decode one durable review-slice kind.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChangeSliceKindError;

impl std::fmt::Display for ChangeSliceKindError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("invalid change slice kind")
    }
}

impl std::error::Error for ChangeSliceKindError {}

/// One repository-local review slice composed by a parent change.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ChangeSlice {
    number: NonZeroU64,
    kind: ChangeSliceKind,
}

/// The parent relationship of one review-slice change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChangeSliceParent {
    number: NonZeroU64,
    kind: ChangeSliceKind,
}

impl ChangeSliceParent {
    /// Creates one parent relationship.
    #[must_use]
    pub const fn new(number: NonZeroU64, kind: ChangeSliceKind) -> Self {
        Self { number, kind }
    }

    /// Returns the repository-local parent change number.
    #[must_use]
    pub const fn number(self) -> NonZeroU64 {
        self.number
    }

    /// Returns whether this slice gates its parent.
    #[must_use]
    pub const fn kind(self) -> ChangeSliceKind {
        self.kind
    }
}

impl ChangeSlice {
    /// Creates one review-slice reference.
    #[must_use]
    pub const fn new(number: NonZeroU64, kind: ChangeSliceKind) -> Self {
        Self { number, kind }
    }

    /// Returns the repository-local slice change number.
    #[must_use]
    pub const fn number(self) -> NonZeroU64 {
        self.number
    }

    /// Returns whether this slice gates its parent.
    #[must_use]
    pub const fn kind(self) -> ChangeSliceKind {
        self.kind
    }
}

impl ChangeReviewDecision {
    /// Returns the durable protocol spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Comment => "comment",
            Self::Approve => "approve",
            Self::RequestChanges => "request_changes",
        }
    }

    /// Returns whether this outcome requires written feedback.
    #[must_use]
    pub const fn requires_body(self) -> bool {
        matches!(self, Self::Comment | Self::RequestChanges)
    }
}

impl TryFrom<&str> for ChangeReviewDecision {
    type Error = ChangeReviewDecisionError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "comment" => Ok(Self::Comment),
            "approve" => Ok(Self::Approve),
            "request_changes" => Ok(Self::RequestChanges),
            _ => Err(ChangeReviewDecisionError),
        }
    }
}

/// Failure to decode one durable review decision.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChangeReviewDecisionError;

impl std::fmt::Display for ChangeReviewDecisionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("invalid change review decision")
    }
}

impl std::error::Error for ChangeReviewDecisionError {}

impl ChangeState {
    /// Returns the durable protocol spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Landed => "landed",
            Self::Closed => "closed",
        }
    }
}

impl TryFrom<&str> for ChangeState {
    type Error = ChangeStateError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "open" => Ok(Self::Open),
            "landed" => Ok(Self::Landed),
            "closed" => Ok(Self::Closed),
            _ => Err(ChangeStateError),
        }
    }
}

/// Failure to decode one durable change state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChangeStateError;

impl std::fmt::Display for ChangeStateError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("invalid change state")
    }
}

impl std::error::Error for ChangeStateError {}

/// How one change references one repository issue.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ChangeIssueRelation {
    /// Records context without changing issue state.
    Relates,
    /// Closes the issue only when the change lands into the default branch.
    Closes,
}

impl ChangeIssueRelation {
    /// Returns the durable protocol spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Relates => "relates",
            Self::Closes => "closes",
        }
    }
}

/// One validated repository issue link supplied with a change.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ChangeIssueLink {
    number: NonZeroU64,
    relation: ChangeIssueRelation,
}

impl ChangeIssueLink {
    /// Creates one issue link.
    #[must_use]
    pub const fn new(number: NonZeroU64, relation: ChangeIssueRelation) -> Self {
        Self { number, relation }
    }

    /// Returns the repository-local issue number.
    #[must_use]
    pub const fn number(self) -> NonZeroU64 {
        self.number
    }

    /// Returns the link behavior.
    #[must_use]
    pub const fn relation(self) -> ChangeIssueRelation {
        self.relation
    }
}
