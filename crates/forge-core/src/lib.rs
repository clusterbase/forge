//! Domain types and invariants shared by Forge components.

use std::{fmt, num::NonZeroU16};

use bstr::BStr;

mod audit;
mod change;
mod content;
mod issue;

pub use audit::{RepositoryAuditOperation, RepositoryAuditOutcome};

pub use change::{
    ChangeIssueLink, ChangeIssueRelation, ChangeReviewDecision, ChangeReviewDecisionError,
    ChangeSlice, ChangeSliceKind, ChangeSliceKindError, ChangeSliceParent, ChangeState,
    ChangeStateError, MAX_CHANGE_DEPENDENCIES, MAX_CHANGE_DEPENDENCY_GRAPH, MAX_CHANGE_ISSUE_LINKS,
    MAX_CHANGE_SLICES,
};
pub use content::{
    ChangeReviewBody, ChangeReviewBodyError, CollaborationContent, CollaborationContentError,
    IssueCommentBody, IssueCommentBodyError,
};
pub use issue::{IssueState, IssueStateError};

/// Maximum encoded size accepted for one version-one segment.
pub const MAX_SEGMENT_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum number of objects accepted in one version-one segment.
pub const MAX_SEGMENT_OBJECTS: usize = 65_536;
/// Maximum published-object dependencies resolved by one publication.
pub const MAX_EXTERNAL_GRAPH_REFERENCES: usize = 65_536;
/// Maximum raw body size accepted by the version-one segment format.
pub const MAX_GIT_OBJECT_BYTES: u64 = 8 * 1024 * 1024;
/// Version of the first Forge immutable segment encoding.
pub const SEGMENT_FORMAT_VERSION: u16 = 1;
/// Maximum UTF-8 byte length accepted for a fully qualified Git ref name.
pub const MAX_REF_NAME_BYTES: u64 = 1_024;
/// Maximum number of refs accepted for one repository snapshot.
pub const MAX_REPOSITORY_REFS: usize = 65_536;
/// Maximum refs accepted in one negotiated atomic update.
pub const MAX_ATOMIC_REF_UPDATES: usize = 256;
/// Maximum immutable segments accepted by one repository import.
pub const MAX_IMPORT_SEGMENTS: usize = 128;
/// Maximum encoded segment bytes accepted across one repository import.
pub const MAX_IMPORT_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// Maximum unique objects accepted across one repository import.
pub const MAX_IMPORT_OBJECTS: usize = 1_048_576;
/// Maximum ref-manifest pages accepted by one repository import.
pub const MAX_IMPORT_REF_PAGES: usize = 256;
/// Maximum refs accepted in one import manifest page.
pub const MAX_IMPORT_REFS_PER_PAGE: usize = 256;
/// Maximum current approvals a protected branch can require before landing.
pub const MAX_REQUIRED_APPROVALS: u16 = 100;
/// Maximum UTF-8 byte length accepted for an actor handle.
const MAX_ACTOR_HANDLE_BYTES: u64 = 255;
/// Maximum UTF-8 byte length accepted for a repository name.
pub const MAX_REPOSITORY_NAME_BYTES: u64 = 100;
/// Maximum byte length accepted for a slash-separated Git source path.
const MAX_GIT_PATH_BYTES: usize = 3_072;
/// Maximum number of components accepted in one Git source path.
pub const MAX_GIT_PATH_DEPTH: usize = 64;
/// Maximum byte length accepted for one Git source path component.
pub const MAX_GIT_PATH_COMPONENT_BYTES: usize = 255;

/// A bounded, byte-preserving path relative to a Git commit's root tree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitPath(Vec<u8>);

impl GitPath {
    /// Validates one slash-separated Git path. An empty path identifies the root tree.
    ///
    /// # Errors
    ///
    /// Returns an error for paths that are over-limit, ambiguous, or contain bytes
    /// that cannot occur in a Git tree entry name.
    pub fn new(path: Vec<u8>) -> Result<Self, GitPathError> {
        if path.len() > MAX_GIT_PATH_BYTES {
            return Err(GitPathError::TooLong);
        }
        if path.is_empty() {
            return Ok(Self(path));
        }
        let mut depth = 0_usize;
        for component in path.split(|byte| *byte == b'/') {
            depth += 1;
            if depth > MAX_GIT_PATH_DEPTH {
                return Err(GitPathError::TooDeep);
            }
            if component.is_empty()
                || component == b"."
                || component == b".."
                || component.contains(&0)
            {
                return Err(GitPathError::InvalidComponent);
            }
            if component.len() > MAX_GIT_PATH_COMPONENT_BYTES {
                return Err(GitPathError::ComponentTooLong);
            }
        }
        Ok(Self(path))
    }

    /// Returns the exact slash-separated path bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Iterates the path's exact components. The root path has no components.
    #[must_use]
    pub fn components(&self) -> impl DoubleEndedIterator<Item = &[u8]> {
        self.0
            .split(|byte| *byte == b'/')
            .filter(|component| !component.is_empty())
    }

    /// Returns whether this path identifies the root tree.
    #[must_use]
    pub const fn is_root(&self) -> bool {
        self.0.is_empty()
    }
}

/// Failure to construct a bounded [`GitPath`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GitPathError {
    /// The complete path exceeds its byte bound.
    TooLong,
    /// The path has too many components.
    TooDeep,
    /// A component is empty, ambiguous, or contains NUL.
    InvalidComponent,
    /// One component exceeds its byte bound.
    ComponentTooLong,
}

impl fmt::Display for GitPathError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::TooLong => "Git path exceeds the byte limit",
            Self::TooDeep => "Git path exceeds the depth limit",
            Self::InvalidComponent => "Git path contains an invalid component",
            Self::ComponentTooLong => "Git path component exceeds the byte limit",
        })
    }
}

impl std::error::Error for GitPathError {}

/// Validated actor handle used as one canonical Git URL path component.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActorHandle(String);

impl ActorHandle {
    /// Validates and owns one canonical actor handle.
    ///
    /// Handles use lowercase ASCII letters, digits, dots, hyphens, and
    /// underscores. The first and last byte must be alphanumeric.
    ///
    /// # Errors
    ///
    /// Returns an error when the handle is too long or is not canonical.
    pub fn new(handle: String) -> Result<Self, ActorHandleError> {
        validate_path_component(&handle, MAX_ACTOR_HANDLE_BYTES).map_err(|error| match error {
            PathComponentError::TooLong { actual, maximum } => {
                ActorHandleError::TooLong { actual, maximum }
            }
            PathComponentError::InvalidFormat => ActorHandleError::InvalidFormat,
        })?;
        if reserved_actor_handle(&handle) {
            return Err(ActorHandleError::InvalidFormat);
        }
        Ok(Self(handle))
    }

    /// Returns the canonical actor handle.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Failure to construct an [`ActorHandle`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActorHandleError {
    /// The actor handle exceeds Forge's fixed UTF-8 byte bound.
    TooLong {
        /// Supplied UTF-8 byte length.
        actual: u64,
        /// Largest accepted UTF-8 byte length.
        maximum: u64,
    },
    /// The actor handle is not a canonical URL path component.
    InvalidFormat,
}

impl fmt::Display for ActorHandleError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLong { actual, maximum } => {
                write!(
                    formatter,
                    "actor handle length {actual} exceeds maximum {maximum}"
                )
            }
            Self::InvalidFormat => formatter.write_str(
                "actor handle must start and end with a lowercase letter or digit, contain only lowercase letters, digits, dots, hyphens, or underscores, and not use a reserved Forge server path",
            ),
        }
    }
}

impl std::error::Error for ActorHandleError {}

/// Validated repository name used as one canonical Git URL path component.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RepositoryName(String);

impl RepositoryName {
    /// Validates and owns one canonical repository name.
    ///
    /// Names use lowercase ASCII letters, digits, dots, hyphens, and
    /// underscores. The first and last byte must be alphanumeric.
    ///
    /// # Errors
    ///
    /// Returns an error when the name is too long or is not canonical.
    pub fn new(name: String) -> Result<Self, RepositoryNameError> {
        validate_path_component(&name, MAX_REPOSITORY_NAME_BYTES).map_err(|error| match error {
            PathComponentError::TooLong { actual, maximum } => {
                RepositoryNameError::TooLong { actual, maximum }
            }
            PathComponentError::InvalidFormat => RepositoryNameError::InvalidFormat,
        })?;
        #[expect(
            clippy::case_sensitive_file_extension_comparisons,
            reason = "canonical repository names contain only lowercase ASCII"
        )]
        if name.ends_with(".git") {
            return Err(RepositoryNameError::InvalidFormat);
        }
        Ok(Self(name))
    }

    /// Returns the canonical repository name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Failure to construct a [`RepositoryName`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RepositoryNameError {
    /// The repository name exceeds Forge's fixed UTF-8 byte bound.
    TooLong {
        /// Supplied UTF-8 byte length.
        actual: u64,
        /// Largest accepted UTF-8 byte length.
        maximum: u64,
    },
    /// The repository name is not a canonical URL path component.
    InvalidFormat,
}

impl fmt::Display for RepositoryNameError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLong { actual, maximum } => {
                write!(
                    formatter,
                    "repository name length {actual} exceeds maximum {maximum}"
                )
            }
            Self::InvalidFormat => formatter.write_str(
                "repository name must start and end with a lowercase letter or digit, contain only lowercase letters, digits, dots, hyphens, or underscores, and not end with .git",
            ),
        }
    }
}

impl std::error::Error for RepositoryNameError {}

fn reserved_actor_handle(handle: &str) -> bool {
    matches!(
        handle,
        "app-config.json" | "assets" | "auth" | "health" | "metrics" | "ready"
    )
}

enum PathComponentError {
    TooLong { actual: u64, maximum: u64 },
    InvalidFormat,
}

fn validate_path_component(value: &str, maximum: u64) -> Result<(), PathComponentError> {
    let actual = u64::try_from(value.len()).unwrap_or(u64::MAX);
    if actual > maximum {
        return Err(PathComponentError::TooLong { actual, maximum });
    }
    let bytes = value.as_bytes();
    let valid_edge = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    let valid_body = |byte: u8| valid_edge(byte) || matches!(byte, b'.' | b'-' | b'_');
    if bytes.first().is_none_or(|byte| !valid_edge(*byte))
        || bytes.last().is_none_or(|byte| !valid_edge(*byte))
        || !bytes.iter().copied().all(valid_body)
    {
        return Err(PathComponentError::InvalidFormat);
    }
    Ok(())
}

/// Kind of actor authenticated by a Forge credential.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActorKind {
    /// A human Forge account.
    Human,
    /// A non-human service identity.
    Service,
}

/// Repository permission granted to an actor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RepositoryPermission {
    /// Read repository refs and reachable objects.
    Read,
    /// Read and publish repository refs and objects.
    Write,
}

/// One of Git's four object kinds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GitObjectKind {
    /// File or arbitrary byte content.
    Blob,
    /// A directory listing.
    Tree,
    /// A repository snapshot and its metadata.
    Commit,
    /// An annotated reference to another object.
    Tag,
}

/// SHA-1 object identifier used by initial Forge repositories.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct GitObjectId([u8; 20]);

impl GitObjectId {
    /// Creates an identifier from a raw SHA-1 digest.
    #[must_use]
    pub const fn from_sha1(bytes: [u8; 20]) -> Self {
        Self(bytes)
    }

    /// Returns the raw 20-byte SHA-1 digest.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 20] {
        &self.0
    }
}

impl fmt::Display for GitObjectId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(formatter, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl std::str::FromStr for GitObjectId {
    type Err = GitObjectIdParseError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let parsed = gix_hash::ObjectId::from_hex(value.as_bytes())
            .map_err(GitObjectIdParseError::InvalidHex)?;
        let digest = parsed
            .as_slice()
            .try_into()
            .map_err(|_| GitObjectIdParseError::UnsupportedFormat)?;
        Ok(Self::from_sha1(digest))
    }
}

/// Failure to parse a canonical Git object identifier.
#[derive(Debug)]
pub enum GitObjectIdParseError {
    /// The identifier was not a complete hexadecimal object ID.
    InvalidHex(<gix_hash::ObjectId as std::str::FromStr>::Err),
    /// The identifier used an object format Forge does not yet support.
    UnsupportedFormat,
}

impl fmt::Display for GitObjectIdParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidHex(error) => error.fmt(formatter),
            Self::UnsupportedFormat => formatter.write_str("unsupported Git object format"),
        }
    }
}

impl std::error::Error for GitObjectIdParseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidHex(error) => Some(error),
            Self::UnsupportedFormat => None,
        }
    }
}

/// Validated fully qualified Git reference name.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitRefName(String);

impl GitRefName {
    /// Validates and owns one fully qualified Git reference name.
    ///
    /// # Errors
    ///
    /// Returns an error when the name exceeds Forge's fixed bound or violates
    /// Git's complete reference-name grammar.
    pub fn new(name: String) -> Result<Self, GitRefNameError> {
        let actual = u64::try_from(name.len()).unwrap_or(u64::MAX);
        if actual > MAX_REF_NAME_BYTES {
            return Err(GitRefNameError::TooLong {
                actual,
                maximum: MAX_REF_NAME_BYTES,
            });
        }
        gix_validate::reference::name(BStr::new(&name)).map_err(GitRefNameError::InvalidFormat)?;
        Ok(Self(name))
    }

    /// Returns the validated fully qualified ref name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Failure to construct a [`GitRefName`].
#[derive(Debug)]
pub enum GitRefNameError {
    /// The ref name exceeds Forge's fixed UTF-8 byte bound.
    TooLong {
        /// Supplied UTF-8 byte length.
        actual: u64,
        /// Largest accepted UTF-8 byte length.
        maximum: u64,
    },
    /// The name violates Git's complete reference-name grammar.
    InvalidFormat(gix_validate::reference::name::Error),
}

/// Exact protected branch and its required current approval count.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProtectedRefPolicy {
    ref_name: GitRefName,
    required_approvals: NonZeroU16,
}

impl ProtectedRefPolicy {
    /// Constructs one bounded policy for a fully qualified branch ref.
    ///
    /// # Errors
    ///
    /// Returns an error when the ref is not a branch or the approval threshold
    /// exceeds [`MAX_REQUIRED_APPROVALS`].
    pub fn new(
        ref_name: GitRefName,
        required_approvals: NonZeroU16,
    ) -> Result<Self, ProtectedRefPolicyError> {
        if !ref_name.as_str().starts_with("refs/heads/") {
            return Err(ProtectedRefPolicyError::NotBranch);
        }
        if required_approvals.get() > MAX_REQUIRED_APPROVALS {
            return Err(ProtectedRefPolicyError::TooManyApprovals);
        }
        Ok(Self {
            ref_name,
            required_approvals,
        })
    }

    /// Returns the exact protected branch ref.
    #[must_use]
    pub const fn ref_name(&self) -> &GitRefName {
        &self.ref_name
    }

    /// Returns the required number of current approvals.
    #[must_use]
    pub const fn required_approvals(&self) -> NonZeroU16 {
        self.required_approvals
    }
}

/// Failure to construct a [`ProtectedRefPolicy`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProtectedRefPolicyError {
    /// Protected refs must identify branches.
    NotBranch,
    /// The required approval threshold exceeds Forge's fixed bound.
    TooManyApprovals,
}

impl fmt::Display for ProtectedRefPolicyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::NotBranch => "protected ref must identify a branch",
            Self::TooManyApprovals => "required approvals exceed the supported limit",
        })
    }
}

impl std::error::Error for ProtectedRefPolicyError {}

impl fmt::Display for GitRefNameError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLong { actual, maximum } => {
                write!(
                    formatter,
                    "ref name length {actual} exceeds maximum {maximum}"
                )
            }
            Self::InvalidFormat(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for GitRefNameError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::TooLong { .. } => None,
            Self::InvalidFormat(error) => Some(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ActorHandle, GitObjectId, GitPath, GitRefName, MAX_GIT_PATH_COMPONENT_BYTES,
        MAX_GIT_PATH_DEPTH, MAX_REF_NAME_BYTES, MAX_REPOSITORY_NAME_BYTES, ProtectedRefPolicy,
        ProtectedRefPolicyError, RepositoryName,
    };
    use std::num::NonZeroU16;

    #[test]
    fn sha1_object_ids_round_trip_canonical_hex() {
        let encoded = "0123456789abcdef0123456789abcdef01234567";
        let parsed = encoded.parse::<GitObjectId>();
        assert!(parsed.is_ok());
        if let Ok(parsed) = parsed {
            assert_eq!(parsed.to_string(), encoded);
        }
        assert!("0123".parse::<GitObjectId>().is_err());
        assert!(
            "z123456789abcdef0123456789abcdef01234567"
                .parse::<GitObjectId>()
                .is_err()
        );
    }

    #[test]
    fn ref_names_follow_git_format_and_forge_length_rules() {
        assert!(GitRefName::new("refs/heads/main".to_owned()).is_ok());
        for invalid in [
            "refs/heads/a..b",
            "refs/heads/trailing.",
            "refs/heads/@{bad",
            "refs/heads/with.lock",
            "main",
            "",
        ] {
            assert!(GitRefName::new(invalid.to_owned()).is_err(), "{invalid}");
        }
        let too_long = "r".repeat(usize::try_from(MAX_REF_NAME_BYTES + 1).unwrap_or(usize::MAX));
        assert!(GitRefName::new(too_long).is_err());
    }

    #[test]
    fn protected_ref_policies_require_bounded_branch_approvals() -> Result<(), std::io::Error> {
        let policy = ProtectedRefPolicy::new(
            GitRefName::new("refs/heads/main".to_owned()).map_err(std::io::Error::other)?,
            NonZeroU16::new(2).ok_or_else(|| std::io::Error::other("positive approvals"))?,
        )
        .map_err(std::io::Error::other)?;
        assert_eq!(policy.ref_name().as_str(), "refs/heads/main");
        assert_eq!(policy.required_approvals().get(), 2);
        let tag = GitRefName::new("refs/tags/release".to_owned()).map_err(std::io::Error::other)?;
        assert!(matches!(
            ProtectedRefPolicy::new(
                tag,
                NonZeroU16::new(1).ok_or_else(|| std::io::Error::other("positive approvals"))?,
            ),
            Err(ProtectedRefPolicyError::NotBranch)
        ));
        let branch =
            GitRefName::new("refs/heads/main".to_owned()).map_err(std::io::Error::other)?;
        assert!(matches!(
            ProtectedRefPolicy::new(
                branch,
                NonZeroU16::new(101).ok_or_else(|| std::io::Error::other("positive approvals"))?,
            ),
            Err(ProtectedRefPolicyError::TooManyApprovals)
        ));
        Ok(())
    }

    #[test]
    fn actor_handles_are_canonical_unreserved_url_path_components() {
        for valid in ["alice", "forge-bot", "forge_core", "forge.rs", "r2"] {
            assert_eq!(
                ActorHandle::new(valid.to_owned()).map(|handle| handle.as_str().to_owned()),
                Ok(valid.to_owned())
            );
        }
        for invalid in [
            "",
            ".alice",
            "alice-",
            "Alice",
            "alice/team",
            "alice team",
            "app-config.json",
            "assets",
            "auth",
            "health",
            "metrics",
            "ready",
        ] {
            assert!(ActorHandle::new(invalid.to_owned()).is_err(), "{invalid}");
        }
    }

    #[test]
    fn repository_names_are_canonical_url_path_components() {
        for valid in ["forge", "forge-cli", "forge_core", "forge.rs", "r2"] {
            assert_eq!(
                RepositoryName::new(valid.to_owned()).map(|name| name.as_str().to_owned()),
                Ok(valid.to_owned())
            );
        }
        for invalid in [
            "",
            ".forge",
            "forge-",
            "Forge",
            "forge/repo",
            "forge repo",
            "forge.git",
        ] {
            assert!(
                RepositoryName::new(invalid.to_owned()).is_err(),
                "{invalid}"
            );
        }
        let too_long =
            "r".repeat(usize::try_from(MAX_REPOSITORY_NAME_BYTES + 1).unwrap_or(usize::MAX));
        assert!(RepositoryName::new(too_long).is_err());
    }

    #[test]
    fn source_paths_preserve_bytes_and_reject_hostile_components() {
        let path = GitPath::new(b"docs/guide\xff.md".to_vec());
        assert!(path.is_ok());
        if let Ok(path) = path {
            assert_eq!(path.as_bytes(), b"docs/guide\xff.md");
            assert_eq!(
                path.components().collect::<Vec<_>>(),
                vec![b"docs".as_slice(), b"guide\xff.md".as_slice()]
            );
        }
        assert!(GitPath::new(Vec::new()).is_ok());
        for invalid in [
            b"/docs".to_vec(),
            b"docs/".to_vec(),
            b"docs//guide".to_vec(),
            b"docs/./guide".to_vec(),
            b"docs/../guide".to_vec(),
            b"docs/a\0b".to_vec(),
        ] {
            assert!(GitPath::new(invalid).is_err());
        }
        assert!(GitPath::new(vec![b'x'; MAX_GIT_PATH_COMPONENT_BYTES + 1]).is_err());
        let too_deep = vec!["x"; MAX_GIT_PATH_DEPTH + 1].join("/").into_bytes();
        assert!(GitPath::new(too_deep).is_err());
    }
}
