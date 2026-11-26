use forge_core::GitObjectId;
use gix_actor::SignatureRef;
use gix_hash::Kind as HashKind;
use thiserror::Error;

use crate::sha1_id;

/// Structured, byte-preserving fields from one validated Git commit body.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParsedCommit {
    tree_id: GitObjectId,
    parent_ids: Vec<GitObjectId>,
    author: GitSignature,
    committer: GitSignature,
    encoding: Option<Vec<u8>>,
    message: Vec<u8>,
}

/// One Git commit author or committer identity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitSignature {
    name: Vec<u8>,
    email: Vec<u8>,
    timestamp_seconds: i64,
    timezone_offset_seconds: i32,
}

impl ParsedCommit {
    /// Returns the tree recorded by the commit.
    #[must_use]
    pub const fn tree_id(&self) -> GitObjectId {
        self.tree_id
    }

    /// Returns parent commits in their encoded order.
    #[must_use]
    pub fn parent_ids(&self) -> &[GitObjectId] {
        &self.parent_ids
    }

    /// Returns the commit author.
    #[must_use]
    pub const fn author(&self) -> &GitSignature {
        &self.author
    }

    /// Returns the commit committer.
    #[must_use]
    pub const fn committer(&self) -> &GitSignature {
        &self.committer
    }

    /// Returns the optional declared message encoding.
    #[must_use]
    pub fn encoding(&self) -> Option<&[u8]> {
        self.encoding.as_deref()
    }

    /// Returns the commit message without requiring UTF-8.
    #[must_use]
    pub fn message(&self) -> &[u8] {
        &self.message
    }
}

impl GitSignature {
    /// Returns the identity name without requiring UTF-8.
    #[must_use]
    pub fn name(&self) -> &[u8] {
        &self.name
    }

    /// Returns the identity email without requiring UTF-8.
    #[must_use]
    pub fn email(&self) -> &[u8] {
        &self.email
    }

    /// Returns seconds since the Unix epoch.
    #[must_use]
    pub const fn timestamp_seconds(&self) -> i64 {
        self.timestamp_seconds
    }

    /// Returns the signed timezone offset in seconds.
    #[must_use]
    pub const fn timezone_offset_seconds(&self) -> i32 {
        self.timezone_offset_seconds
    }
}

/// Parses one Git commit body into source-query fields.
///
/// # Errors
///
/// Returns an error when the body or either signature timestamp is invalid.
pub fn parse_commit(data: &[u8]) -> Result<ParsedCommit, CommitParseError> {
    let (commit, author, committer) = validated_commit(data)?;
    Ok(ParsedCommit {
        tree_id: sha1_id(commit.tree().as_slice()),
        parent_ids: commit
            .parents()
            .map(|parent| sha1_id(parent.as_slice()))
            .collect(),
        author,
        committer,
        encoding: commit.encoding.map(|encoding| encoding.to_vec()),
        message: commit.message.to_vec(),
    })
}

pub(crate) fn validate_commit(data: &[u8]) -> Result<(), CommitParseError> {
    validated_commit(data).map(|_| ())
}

fn validated_commit(
    data: &[u8],
) -> Result<(gix_object::CommitRef<'_>, GitSignature, GitSignature), CommitParseError> {
    let commit = gix_object::CommitRef::from_bytes(data, HashKind::Sha1)
        .map_err(CommitParseError::InvalidObject)?;
    let author = signature(commit.author.as_ref())?;
    let committer = signature(commit.committer.as_ref())?;
    Ok((commit, author, committer))
}

fn signature(raw: &[u8]) -> Result<GitSignature, CommitParseError> {
    let signature =
        SignatureRef::from_bytes(raw).map_err(|_| CommitParseError::InvalidSignature)?;
    let time = signature
        .time()
        .map_err(CommitParseError::InvalidSignatureTime)?;
    Ok(GitSignature {
        name: signature.name.to_vec(),
        email: signature.email.to_vec(),
        timestamp_seconds: time.seconds,
        timezone_offset_seconds: time.offset,
    })
}

/// Failure to decode source-query fields from a Git commit body.
#[derive(Debug, Error)]
pub enum CommitParseError {
    /// The commit body did not follow Git's object grammar.
    #[error("invalid Git commit: {0}")]
    InvalidObject(#[source] gix_object::decode::Error),
    /// An author or committer signature was malformed.
    #[error("invalid Git signature")]
    InvalidSignature,
    /// An author or committer timestamp was malformed.
    #[error("invalid Git signature timestamp: {0}")]
    InvalidSignatureTime(#[source] gix_date::Error),
}
