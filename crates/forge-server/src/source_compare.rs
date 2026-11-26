use std::{collections::BTreeMap, sync::Arc};

use forge_core::{GitObjectId, GitObjectKind, MAX_SEGMENT_BYTES};
use forge_objects::{GitTreeEntry, GitTreeEntryKind, TreeParseError, parse_tree};
use forge_protocol::v1::{
    CompareCommitsResponse, ComparedEntry as ProtoComparedEntry, PathChange as ProtoPathChange,
    PathChangeKind, TreeEntryKind,
};
use prost::Message as _;
use tokio_postgres::Client;
use tonic::Status;
use uuid::Uuid;

use crate::{
    ObjectReadError, ObjectReader, source_service::SourceAdmission, storage::ImmutableStore,
};

const MAX_COMPARISON_CHANGES: usize = 10_000;
const MAX_COMPARISON_PATH_BYTES: usize = 4_096;
const MAX_COMPARISON_TREES: usize = 1_024;
const COMPARISON_RESPONSE_OVERHEAD_RESERVE: usize = 256;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ComparedEntry {
    pub(super) object_id: GitObjectId,
    pub(super) kind: GitTreeEntryKind,
    pub(super) mode: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ChangeKind {
    Added,
    Deleted,
    Modified,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PathChange {
    pub(super) path: Vec<u8>,
    pub(super) kind: ChangeKind,
    pub(super) old_entry: Option<ComparedEntry>,
    pub(super) new_entry: Option<ComparedEntry>,
}

struct TreeWork {
    path: Vec<u8>,
    base: Option<GitObjectId>,
    head: Option<GitObjectId>,
}

struct ComparisonState {
    pending: Vec<TreeWork>,
    changes: Vec<PathChange>,
    scheduled_trees: usize,
    response_bytes: usize,
    maximum_response_bytes: usize,
}

struct LoadedTree {
    entries: Vec<GitTreeEntry>,
    byte_length: usize,
}

trait TreeLoader: Sync {
    async fn load_tree(&self, object_id: GitObjectId) -> Result<LoadedTree, Status>;
}

struct PublishedTreeLoader<'a, S> {
    database: &'a Client,
    authority: &'a S,
    object_reader: &'a ObjectReader,
    repository_id: Uuid,
    admission: &'a Arc<SourceAdmission>,
}

pub(super) struct PublishedTreeSource<'a, S> {
    pub(super) database: &'a Client,
    pub(super) authority: &'a S,
    pub(super) object_reader: &'a ObjectReader,
    pub(super) repository_id: Uuid,
    pub(super) admission: &'a Arc<SourceAdmission>,
}

impl<S> TreeLoader for PublishedTreeLoader<'_, S>
where
    S: ImmutableStore + Send + Sync,
{
    async fn load_tree(&self, object_id: GitObjectId) -> Result<LoadedTree, Status> {
        let (kind, bytes) = self
            .object_reader
            .read_published_parts_from(self.database, self.authority, self.repository_id, object_id)
            .await
            .map_err(|error| map_tree_read_error(&error))?;
        if kind != GitObjectKind::Tree {
            return Err(Status::data_loss(
                "published comparison tree has a conflicting object kind",
            ));
        }
        let byte_length = bytes.len();
        let parsing_admission = Arc::clone(self.admission);
        let entries = tokio::task::spawn_blocking(move || {
            let _admission = parsing_admission;
            parse_tree(&bytes).map_err(|error| map_tree_parse_error(&error))
        })
        .await
        .map_err(|_| Status::internal("comparison tree parser stopped unexpectedly"))??;
        Ok(LoadedTree {
            entries,
            byte_length,
        })
    }
}

pub(super) async fn compare_published_trees<S>(
    source: PublishedTreeSource<'_, S>,
    base_tree_id: GitObjectId,
    head_tree_id: GitObjectId,
    maximum_response_bytes: usize,
) -> Result<Vec<PathChange>, Status>
where
    S: ImmutableStore + Send + Sync,
{
    compare_with_loader(
        &PublishedTreeLoader {
            database: source.database,
            authority: source.authority,
            object_reader: source.object_reader,
            repository_id: source.repository_id,
            admission: source.admission,
        },
        base_tree_id,
        head_tree_id,
        maximum_response_bytes,
    )
    .await
}

async fn compare_with_loader<L: TreeLoader>(
    loader: &L,
    base_tree_id: GitObjectId,
    head_tree_id: GitObjectId,
    maximum_response_bytes: usize,
) -> Result<Vec<PathChange>, Status> {
    let mut state = ComparisonState {
        pending: vec![TreeWork {
            path: Vec::new(),
            base: Some(base_tree_id),
            head: Some(head_tree_id),
        }],
        changes: Vec::new(),
        scheduled_trees: 1,
        response_bytes: 0,
        maximum_response_bytes,
    };
    let mut tree_bytes = 0_u64;
    while let Some(work) = state.pending.pop() {
        if work.base == work.head {
            continue;
        }
        let (base, head) = tokio::try_join!(
            load_entries(loader, work.base),
            load_entries(loader, work.head)
        )?;
        add_tree_bytes(&mut tree_bytes, base.byte_length, head.byte_length)?;
        let mut entries = BTreeMap::new();
        for entry in base.entries {
            entries
                .entry(entry.name().to_vec())
                .or_insert((Some(entry), None));
        }
        for entry in head.entries {
            entries
                .entry(entry.name().to_vec())
                .and_modify(|pair| pair.1 = Some(entry.clone()))
                .or_insert((None, Some(entry)));
        }
        for (name, (base, head)) in entries {
            let path = joined_path(&work.path, &name)?;
            plan_entry(path, base.as_ref(), head.as_ref(), &mut state)?;
        }
    }
    state
        .changes
        .sort_unstable_by(|left, right| left.path.cmp(&right.path));
    Ok(state.changes)
}

async fn load_entries<L: TreeLoader>(
    loader: &L,
    object_id: Option<GitObjectId>,
) -> Result<LoadedTree, Status> {
    let Some(object_id) = object_id else {
        return Ok(LoadedTree {
            entries: Vec::new(),
            byte_length: 0,
        });
    };
    loader.load_tree(object_id).await
}

fn add_tree_bytes(total_bytes: &mut u64, base: usize, head: usize) -> Result<(), Status> {
    let byte_length = base
        .checked_add(head)
        .and_then(|length| u64::try_from(length).ok())
        .ok_or_else(|| Status::resource_exhausted("comparison tree is too large"))?;
    *total_bytes = total_bytes.saturating_add(byte_length);
    if *total_bytes > MAX_SEGMENT_BYTES {
        return Err(Status::resource_exhausted(
            "comparison exceeds the tree byte limit",
        ));
    }
    Ok(())
}

fn plan_entry(
    path: Vec<u8>,
    base: Option<&GitTreeEntry>,
    head: Option<&GitTreeEntry>,
    state: &mut ComparisonState,
) -> Result<(), Status> {
    if entries_match(base, head) {
        return Ok(());
    }
    let base_tree = tree_id(base);
    let head_tree = tree_id(head);
    if base_tree.is_some() || head_tree.is_some() {
        if state.scheduled_trees == MAX_COMPARISON_TREES {
            return Err(Status::resource_exhausted(
                "comparison exceeds the tree traversal limit",
            ));
        }
        state.scheduled_trees += 1;
        state.pending.push(TreeWork {
            path: path.clone(),
            base: base_tree,
            head: head_tree,
        });
    }
    let old_entry = base.and_then(leaf_entry);
    let new_entry = head.and_then(leaf_entry);
    if old_entry.is_some() || new_entry.is_some() {
        push_change(state, path, old_entry, new_entry)?;
    }
    Ok(())
}

pub(super) fn comparison_response(
    base_commit_id: GitObjectId,
    base_generation: i64,
    head_commit_id: GitObjectId,
    head_generation: i64,
    changes: Vec<PathChange>,
    maximum_bytes: usize,
) -> Result<CompareCommitsResponse, Status> {
    let response = CompareCommitsResponse {
        base_commit_id: base_commit_id.to_string(),
        base_generation,
        head_commit_id: head_commit_id.to_string(),
        head_generation,
        changes: changes.into_iter().map(path_change).collect(),
    };
    if response.encoded_len() > maximum_bytes {
        return Err(Status::resource_exhausted(
            "comparison response exceeds the source-query size limit",
        ));
    }
    Ok(response)
}

fn path_change(change: PathChange) -> ProtoPathChange {
    ProtoPathChange {
        path: change.path,
        kind: match change.kind {
            ChangeKind::Added => PathChangeKind::Added,
            ChangeKind::Deleted => PathChangeKind::Deleted,
            ChangeKind::Modified => PathChangeKind::Modified,
        }
        .into(),
        old_entry: change.old_entry.as_ref().map(compared_entry),
        new_entry: change.new_entry.as_ref().map(compared_entry),
    }
}

fn compared_entry(entry: &ComparedEntry) -> ProtoComparedEntry {
    ProtoComparedEntry {
        object_id: entry.object_id.to_string(),
        kind: match entry.kind {
            GitTreeEntryKind::Blob => TreeEntryKind::Blob,
            GitTreeEntryKind::Tree => TreeEntryKind::Tree,
            GitTreeEntryKind::Commit => TreeEntryKind::Commit,
        }
        .into(),
        mode: entry.mode,
    }
}

fn map_tree_read_error(error: &ObjectReadError) -> Status {
    match error {
        ObjectReadError::NotFound
        | ObjectReadError::InvalidCatalog
        | ObjectReadError::InvalidPayload(_) => {
            Status::data_loss("published comparison tree failed integrity validation")
        }
        ObjectReadError::Catalog(_) | ObjectReadError::Authority(_) => {
            Status::internal("published comparison tree read failed")
        }
    }
}

fn map_tree_parse_error(error: &TreeParseError) -> Status {
    match error {
        TreeParseError::TooManyEntries { .. } => {
            Status::resource_exhausted("published comparison tree exceeds the entry limit")
        }
        TreeParseError::InvalidObject(_)
        | TreeParseError::InvalidName
        | TreeParseError::UnsortedOrDuplicate => {
            Status::data_loss("published comparison tree could not be decoded")
        }
    }
}

fn entries_match(base: Option<&GitTreeEntry>, head: Option<&GitTreeEntry>) -> bool {
    matches!((base, head), (Some(base), Some(head)) if base.object_id() == head.object_id() && base.mode() == head.mode())
}

fn tree_id(entry: Option<&GitTreeEntry>) -> Option<GitObjectId> {
    entry
        .filter(|entry| entry.kind() == GitTreeEntryKind::Tree)
        .map(GitTreeEntry::object_id)
}

fn leaf_entry(entry: &GitTreeEntry) -> Option<ComparedEntry> {
    (entry.kind() != GitTreeEntryKind::Tree).then(|| ComparedEntry {
        object_id: entry.object_id(),
        kind: entry.kind(),
        mode: entry.mode(),
    })
}

fn push_change(
    state: &mut ComparisonState,
    path: Vec<u8>,
    old_entry: Option<ComparedEntry>,
    new_entry: Option<ComparedEntry>,
) -> Result<(), Status> {
    if state.changes.len() == MAX_COMPARISON_CHANGES {
        return Err(Status::resource_exhausted(
            "comparison exceeds the changed-path limit",
        ));
    }
    let kind = match (&old_entry, &new_entry) {
        (None, Some(_)) => ChangeKind::Added,
        (Some(_), None) => ChangeKind::Deleted,
        (Some(_), Some(_)) => ChangeKind::Modified,
        (None, None) => return Ok(()),
    };
    let change = PathChange {
        path,
        kind,
        old_entry,
        new_entry,
    };
    let encoded_length = path_change(change.clone()).encoded_len();
    let contribution = 1_usize
        .saturating_add(prost::length_delimiter_len(encoded_length))
        .saturating_add(encoded_length);
    let change_budget = state
        .maximum_response_bytes
        .saturating_sub(COMPARISON_RESPONSE_OVERHEAD_RESERVE);
    if state.response_bytes.saturating_add(contribution) > change_budget {
        return Err(Status::resource_exhausted(
            "comparison response exceeds the source-query size limit",
        ));
    }
    state.response_bytes += contribution;
    state.changes.push(change);
    Ok(())
}

fn joined_path(parent: &[u8], name: &[u8]) -> Result<Vec<u8>, Status> {
    let length = parent
        .len()
        .checked_add(usize::from(!parent.is_empty()))
        .and_then(|length| length.checked_add(name.len()))
        .ok_or_else(|| Status::resource_exhausted("comparison path is too long"))?;
    if length > MAX_COMPARISON_PATH_BYTES {
        return Err(Status::resource_exhausted("comparison path is too long"));
    }
    let mut path = Vec::with_capacity(length);
    path.extend_from_slice(parent);
    if !parent.is_empty() {
        path.push(b'/');
    }
    path.extend_from_slice(name);
    Ok(path)
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, sync::Arc, time::Duration};

    use forge_core::GitObjectId;
    use forge_objects::{TreeParseError, parse_tree};
    use tokio::sync::Barrier;
    use tonic::{Code, Status};

    use super::{
        COMPARISON_RESPONSE_OVERHEAD_RESERVE, ChangeKind, LoadedTree, MAX_COMPARISON_TREES,
        TreeLoader, compare_with_loader, map_tree_parse_error,
    };

    struct MemoryTrees(HashMap<GitObjectId, Vec<u8>>);

    impl TreeLoader for MemoryTrees {
        async fn load_tree(&self, object_id: GitObjectId) -> Result<LoadedTree, Status> {
            let bytes = self
                .0
                .get(&object_id)
                .ok_or_else(|| Status::data_loss("test tree is missing"))?;
            Ok(LoadedTree {
                entries: parse_tree(bytes).map_err(|_| Status::data_loss("invalid test tree"))?,
                byte_length: bytes.len(),
            })
        }
    }

    struct ConcurrentTrees {
        trees: HashMap<GitObjectId, Vec<u8>>,
        started: Arc<Barrier>,
    }

    impl TreeLoader for ConcurrentTrees {
        async fn load_tree(&self, object_id: GitObjectId) -> Result<LoadedTree, Status> {
            self.started.wait().await;
            let bytes = self
                .trees
                .get(&object_id)
                .ok_or_else(|| Status::data_loss("test tree is missing"))?;
            Ok(LoadedTree {
                entries: parse_tree(bytes).map_err(|_| Status::data_loss("invalid test tree"))?,
                byte_length: bytes.len(),
            })
        }
    }

    #[test]
    fn recursive_comparison_returns_ordered_leaf_changes() -> Result<(), Box<dyn std::error::Error>>
    {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let base_root = id(1);
                let head_root = id(2);
                let base_nested = id(3);
                let head_nested = id(4);
                let trees = MemoryTrees(HashMap::from([
                    (
                        base_root,
                        tree(&[
                            ("100644", b"change", id(11)),
                            ("100644", b"delete", id(12)),
                            ("40000", b"dir", base_nested),
                            ("100644", b"keep", id(10)),
                        ]),
                    ),
                    (
                        head_root,
                        tree(&[
                            ("100644", b"add", id(14)),
                            ("100644", b"change", id(13)),
                            ("40000", b"dir", head_nested),
                            ("100644", b"keep", id(10)),
                        ]),
                    ),
                    (
                        base_nested,
                        tree(&[("100644", b"common", id(16)), ("100644", b"old", id(15))]),
                    ),
                    (
                        head_nested,
                        tree(&[("100644", b"common", id(16)), ("100644", b"new", id(17))]),
                    ),
                ]));

                let changes = compare_with_loader(&trees, base_root, head_root, usize::MAX).await?;
                let summary = changes
                    .iter()
                    .map(|change| (change.path.as_slice(), change.kind))
                    .collect::<Vec<_>>();

                assert_eq!(
                    summary,
                    vec![
                        (b"add".as_slice(), ChangeKind::Added),
                        (b"change".as_slice(), ChangeKind::Modified),
                        (b"delete".as_slice(), ChangeKind::Deleted),
                        (b"dir/new".as_slice(), ChangeKind::Added),
                        (b"dir/old".as_slice(), ChangeKind::Deleted),
                    ]
                );
                Ok(())
            })
    }

    #[test]
    fn wide_tree_is_rejected_before_child_reads() -> Result<(), Box<dyn std::error::Error>> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let base_root = id(1);
                let head_root = id(2);
                let entries = (0..MAX_COMPARISON_TREES)
                    .map(|index| {
                        (
                            "40000",
                            format!("directory-{index:04}").into_bytes(),
                            numbered_id(index),
                        )
                    })
                    .collect::<Vec<_>>();
                let entry_refs = entries
                    .iter()
                    .map(|(mode, name, object_id)| (*mode, name.as_slice(), *object_id))
                    .collect::<Vec<_>>();
                let trees = MemoryTrees(HashMap::from([
                    (base_root, Vec::new()),
                    (head_root, tree(&entry_refs)),
                ]));

                let error = compare_with_loader(&trees, base_root, head_root, usize::MAX)
                    .await
                    .err()
                    .ok_or("wide comparison was accepted")?;

                assert_eq!(error.code(), Code::ResourceExhausted);
                Ok(())
            })
    }

    #[test]
    fn oversized_tree_is_reported_as_resource_exhaustion() {
        let error = map_tree_parse_error(&TreeParseError::TooManyEntries { maximum: 1 });
        assert_eq!(error.code(), Code::ResourceExhausted);
    }

    #[test]
    fn response_budget_is_enforced_before_retaining_a_change()
    -> Result<(), Box<dyn std::error::Error>> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let base_root = id(1);
                let head_root = id(2);
                let trees = MemoryTrees(HashMap::from([
                    (base_root, Vec::new()),
                    (head_root, tree(&[("100644", b"added", id(3))])),
                ]));
                let error = compare_with_loader(
                    &trees,
                    base_root,
                    head_root,
                    COMPARISON_RESPONSE_OVERHEAD_RESERVE,
                )
                .await
                .err()
                .ok_or("comparison exceeded its response budget")?;
                assert_eq!(error.code(), Code::ResourceExhausted);
                Ok(())
            })
    }

    #[test]
    fn base_and_head_trees_load_concurrently() -> Result<(), Box<dyn std::error::Error>> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let base_root = id(1);
                let head_root = id(2);
                let trees = ConcurrentTrees {
                    trees: HashMap::from([
                        (base_root, tree(&[("100644", b"file", id(3))])),
                        (head_root, tree(&[("100644", b"file", id(4))])),
                    ]),
                    started: Arc::new(Barrier::new(2)),
                };
                tokio::time::timeout(
                    Duration::from_secs(1),
                    compare_with_loader(&trees, base_root, head_root, usize::MAX),
                )
                .await??;
                Ok(())
            })
    }

    const fn id(byte: u8) -> GitObjectId {
        GitObjectId::from_sha1([byte; 20])
    }

    fn numbered_id(index: usize) -> GitObjectId {
        let mut bytes = [0_u8; 20];
        bytes[..8].copy_from_slice(&index.to_be_bytes());
        GitObjectId::from_sha1(bytes)
    }

    fn tree(entries: &[(&str, &[u8], GitObjectId)]) -> Vec<u8> {
        let mut body = Vec::new();
        for (mode, name, object_id) in entries {
            body.extend_from_slice(mode.as_bytes());
            body.push(b' ');
            body.extend_from_slice(name);
            body.push(0);
            body.extend_from_slice(object_id.as_bytes());
        }
        body
    }
}
