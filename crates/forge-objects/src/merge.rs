use std::collections::HashSet;

use forge_core::{GitObjectId, GitObjectKind, MAX_SEGMENT_BYTES, MAX_SEGMENT_OBJECTS};
use git2::{Config, MergeOptions, ObjectType, Oid, Repository, RepositoryInitOptions};

use crate::{GitObject, SegmentError};

/// Failure to construct a bounded, conflict-free merge commit.
#[derive(Debug, thiserror::Error)]
pub enum MergeError {
    /// The branches have no common ancestor or require conflict resolution.
    #[error(
        "branches conflict or have no common ancestor; resolve locally and push a new revision"
    )]
    Conflict,
    /// The input or generated graph exceeds the merge budget.
    #[error("merge exceeds the object or byte limit")]
    Limit,
    /// Git rejected the object graph or merge operation.
    #[error("Git merge failed: {0}")]
    Git(#[from] git2::Error),
    /// A generated object failed Forge's ordinary validation.
    #[error("merge object is invalid: {0}")]
    Object(#[from] SegmentError),
    /// The host cannot provide an isolated merge workspace.
    #[error("merge workspace isolation failed: {0}")]
    Isolation(#[from] std::io::Error),
}

/// Merges exact commits using an isolated libgit2 object database.
///
/// Uses the caller-owned empty scratch directory. Returns only newly generated
/// objects, ending in the two-parent merge commit.
/// Parents are ordered target then reviewed head. No worktree, hooks, network,
/// user configuration, or external merge drivers participate.
///
/// # Errors
///
/// Rejects unrelated histories, conflicts, oversized graphs, invalid objects,
/// and failures creating or using the disposable object database.
pub fn merge_commits(
    directory: &std::path::Path,
    objects: &[GitObject],
    target: GitObjectId,
    head: GitObjectId,
) -> Result<Vec<GitObject>, MergeError> {
    // libgit2 has no per-repository switch for system attributes. Our immutable
    // service image has none; fail closed on other Unix hosts instead of letting
    // host policy alter repository contents or mutating process-global options.
    reject_system_attributes(std::path::Path::new("/etc/gitattributes"))?;
    check_budget(
        objects.len(),
        objects.iter().map(|object| object.data().len()).sum(),
    )?;
    let repository = Repository::init_opts(
        directory,
        RepositoryInitOptions::new()
            .bare(true)
            .external_template(false),
    )?;
    let mut config = Config::open(&repository.path().join("config"))?;
    config.set_str("core.attributesFile", "/dev/null")?;
    repository.set_config(&config)?;
    let odb = repository.odb()?;
    let mut existing = HashSet::with_capacity(objects.len());
    for object in objects {
        let id = odb.write(object_type(object.kind()), object.data())?;
        if id.as_bytes() != object.id().as_bytes() {
            return Err(MergeError::Git(git2::Error::from_str("object ID mismatch")));
        }
        existing.insert(id);
    }
    let target = repository.find_commit(Oid::from_bytes(target.as_bytes())?)?;
    let head = repository.find_commit(Oid::from_bytes(head.as_bytes())?)?;
    // Bare repositories still read tracked attributes from their index.
    repository.index()?.read_tree(&target.tree()?)?;
    match repository.merge_base(target.id(), head.id()) {
        Ok(_) => {}
        Err(error) if error.code() == git2::ErrorCode::NotFound => {
            return Err(MergeError::Conflict);
        }
        Err(error) => return Err(error.into()),
    }
    let mut options = MergeOptions::new();
    options
        .find_renames(true)
        .target_limit(200)
        .recursion_limit(32);
    let mut index = repository.merge_commits(&target, &head, Some(&options))?;
    if index.has_conflicts() {
        return Err(MergeError::Conflict);
    }
    let tree = index.write_tree_to(&repository)?;
    // Stable content makes concurrent attempts at the same revision identical.
    let timestamp = target.time().seconds().max(head.time().seconds());
    let commit = GitObject::new(GitObjectKind::Commit, format!(
        "tree {tree}\nparent {}\nparent {}\nauthor Forge <forge@localhost> {timestamp} +0000\ncommitter Forge <forge@localhost> {timestamp} +0000\n\nMerge reviewed change\n",
        target.id(), head.id(),
    ).into_bytes())?;
    let mut result = Vec::new();
    let mut pending = vec![tree];
    let mut bytes = commit.data().len();
    while let Some(id) = pending.pop() {
        if !existing.insert(id) {
            continue;
        }
        let object = odb.read(id)?;
        let kind = match object.kind() {
            ObjectType::Tree => GitObjectKind::Tree,
            ObjectType::Blob => GitObjectKind::Blob,
            _ => {
                return Err(MergeError::Git(git2::Error::from_str(
                    "unexpected merge object",
                )));
            }
        };
        bytes = bytes.saturating_add(object.len());
        check_budget(result.len() + 2, bytes)?;
        let object = GitObject::new(kind, object.data().to_vec())?;
        for reference in object.references() {
            pending.push(Oid::from_bytes(reference.id().as_bytes())?);
        }
        check_budget(result.len() + pending.len() + 1, bytes)?;
        result.push(object);
    }
    result.push(commit);
    Ok(result)
}

fn reject_system_attributes(path: &std::path::Path) -> Result<(), std::io::Error> {
    match path.symlink_metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
        Ok(_) => Err(std::io::Error::other(
            "server-side merges require /etc/gitattributes to be absent",
        )),
    }
}

const fn check_budget(count: usize, bytes: usize) -> Result<(), MergeError> {
    if count > MAX_SEGMENT_OBJECTS || bytes as u64 > MAX_SEGMENT_BYTES {
        return Err(MergeError::Limit);
    }
    Ok(())
}

const fn object_type(kind: GitObjectKind) -> ObjectType {
    match kind {
        GitObjectKind::Blob => ObjectType::Blob,
        GitObjectKind::Tree => ObjectType::Tree,
        GitObjectKind::Commit => ObjectType::Commit,
        GitObjectKind::Tag => ObjectType::Tag,
    }
}

#[cfg(test)]
mod tests;
