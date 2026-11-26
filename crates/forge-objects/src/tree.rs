use forge_core::GitObjectId;
use gix_hash::Kind as HashKind;
use thiserror::Error;

use crate::sha1_id;

/// Maximum number of entries returned by one source tree query.
const MAX_TREE_ENTRIES: usize = 65_536;

/// One immediate entry in a Git tree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitTreeEntry {
    name: Vec<u8>,
    object_id: GitObjectId,
    kind: GitTreeEntryKind,
    mode: u32,
}

/// Kind of object referenced by a Git tree entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GitTreeEntryKind {
    /// A regular file, executable file, or symbolic link.
    Blob,
    /// A nested directory tree.
    Tree,
    /// A submodule commit.
    Commit,
}

impl GitTreeEntry {
    /// Returns the entry name without requiring UTF-8.
    #[must_use]
    pub fn name(&self) -> &[u8] {
        &self.name
    }

    /// Returns the referenced object identifier.
    #[must_use]
    pub const fn object_id(&self) -> GitObjectId {
        self.object_id
    }

    /// Returns the object kind implied by the entry mode.
    #[must_use]
    pub const fn kind(&self) -> GitTreeEntryKind {
        self.kind
    }

    /// Returns the numeric Git tree mode.
    #[must_use]
    pub const fn mode(&self) -> u32 {
        self.mode
    }
}

/// Parses one Git tree body into bounded source-query entries.
///
/// # Errors
///
/// Returns an error when the body is malformed or exceeds the entry bound.
pub fn parse_tree(data: &[u8]) -> Result<Vec<GitTreeEntry>, TreeParseError> {
    parse_tree_with_limit(data, MAX_TREE_ENTRIES)
}

pub(crate) fn validate_tree(data: &[u8]) -> Result<(), TreeParseError> {
    parse_tree_with_limit(data, usize::MAX).map(drop)
}

fn parse_tree_with_limit(data: &[u8], maximum: usize) -> Result<Vec<GitTreeEntry>, TreeParseError> {
    let mut entries = Vec::new();
    let mut previous: Option<gix_object::tree::EntryRef<'_>> = None;
    for entry in gix_object::TreeRefIter::from_bytes(data, HashKind::Sha1) {
        if entries.len() == maximum {
            return Err(TreeParseError::TooManyEntries { maximum });
        }
        let entry = entry.map_err(TreeParseError::InvalidObject)?;
        if entry.filename.is_empty() || entry.filename.contains(&b'/') {
            return Err(TreeParseError::InvalidName);
        }
        if previous.is_some_and(|previous| previous.filename == entry.filename || previous >= entry)
        {
            return Err(TreeParseError::UnsortedOrDuplicate);
        }
        previous = Some(entry);
        let kind = match entry.mode.kind() {
            gix_object::tree::EntryKind::Tree => GitTreeEntryKind::Tree,
            gix_object::tree::EntryKind::Blob
            | gix_object::tree::EntryKind::BlobExecutable
            | gix_object::tree::EntryKind::Link => GitTreeEntryKind::Blob,
            gix_object::tree::EntryKind::Commit => GitTreeEntryKind::Commit,
        };
        entries.push(GitTreeEntry {
            name: entry.filename.to_vec(),
            object_id: sha1_id(entry.oid.as_bytes()),
            kind,
            mode: u32::from(entry.mode.value()),
        });
    }
    Ok(entries)
}

/// Failure to decode source-query entries from a Git tree body.
#[derive(Debug, Error)]
pub enum TreeParseError {
    /// The tree body did not follow Git's object grammar.
    #[error("invalid Git tree")]
    InvalidObject(#[source] gix_object::decode::Error),
    /// An entry name was empty or contained a path separator.
    #[error("Git tree contains an invalid entry name")]
    InvalidName,
    /// Entries were not in canonical Git order or repeated a name.
    #[error("Git tree entries are unsorted or duplicated")]
    UnsortedOrDuplicate,
    /// The tree contains more entries than one source query may return.
    #[error("Git tree exceeds the {maximum}-entry source-query limit")]
    TooManyEntries {
        /// Largest accepted entry count.
        maximum: usize,
    },
}

#[cfg(test)]
mod tests {
    use super::{TreeParseError, parse_tree_with_limit};

    fn tree_body(names: &[u8]) -> Vec<u8> {
        let mut body = Vec::new();
        for name in names {
            body.extend_from_slice(b"100644 ");
            body.push(*name);
            body.push(0);
            body.extend_from_slice(&[0x11; 20]);
        }
        body
    }

    #[test]
    fn parse_tree_accepts_exactly_the_source_query_bound() {
        let parsed = parse_tree_with_limit(&tree_body(b"a"), 1);

        assert!(
            matches!(&parsed, Ok(entries) if entries.len() == 1),
            "unexpected result: {parsed:?}"
        );
    }

    #[test]
    fn parse_tree_rejects_entries_beyond_the_source_query_bound() {
        let error = parse_tree_with_limit(&tree_body(b"ab"), 1).err();

        assert!(
            matches!(error, Some(TreeParseError::TooManyEntries { maximum: 1 })),
            "unexpected result: {error:?}"
        );
    }

    #[test]
    fn parse_tree_rejects_ambiguous_component_names() {
        for names in &[
            &[b"".as_slice()][..],
            &[b"a/b".as_slice()][..],
            &[b"same".as_slice(), b"same".as_slice()],
        ] {
            let parsed = parse_tree_with_limit(&tree_entries(names), 2);
            assert!(parsed.is_err(), "ambiguous tree was accepted: {parsed:?}");
        }
    }

    fn tree_entries(names: &[&[u8]]) -> Vec<u8> {
        let mut body = Vec::new();
        for name in names {
            body.extend_from_slice(b"100644 ");
            body.extend_from_slice(name);
            body.push(0);
            body.extend_from_slice(&[0x11; 20]);
        }
        body
    }
}
