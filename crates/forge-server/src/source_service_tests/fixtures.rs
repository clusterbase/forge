use forge_core::{GitObjectId, GitObjectKind};
use forge_objects::GitObject;

use super::TestResult;

pub(super) struct SourceGraph {
    pub(super) objects: Vec<GitObject>,
    pub(super) commit_id: GitObjectId,
    pub(super) tree_id: GitObjectId,
    pub(super) parent_commit_id: GitObjectId,
    pub(super) unreachable_commit_id: GitObjectId,
}

pub(super) fn graph_with_unreachable_objects() -> TestResult<SourceGraph> {
    let blob = GitObject::new(GitObjectKind::Blob, expected_blob())?;
    let mut nested_tree_body = b"100644 guide\xfe.txt\0".to_vec();
    nested_tree_body.extend_from_slice(blob.id().as_bytes());
    let nested_tree = GitObject::new(GitObjectKind::Tree, nested_tree_body)?;
    let mut tree_body = Vec::new();
    for (mode, name, object_id) in [
        ("100644", b"README\xff.md".as_slice(), *blob.id()),
        ("100755", b"bin".as_slice(), *blob.id()),
        ("40000", b"docs".as_slice(), *nested_tree.id()),
        ("120000", b"link".as_slice(), *blob.id()),
        (
            "160000",
            b"module".as_slice(),
            GitObjectId::from_sha1([0x11; 20]),
        ),
    ] {
        tree_body.extend_from_slice(mode.as_bytes());
        tree_body.push(b' ');
        tree_body.extend_from_slice(name);
        tree_body.push(0);
        tree_body.extend_from_slice(object_id.as_bytes());
    }
    let tree = GitObject::new(GitObjectKind::Tree, tree_body)?;
    let tree_id = *tree.id();
    let parent = GitObject::new(
        GitObjectKind::Commit,
        format!("tree {tree_id}\nauthor Parent <parent@example.com> 5 +0000\ncommitter Parent <parent@example.com> 5 +0000\n\nparent message\n").into_bytes(),
    )?;
    let parent_commit_id = *parent.id();
    let mut commit_body =
        format!("tree {tree_id}\nparent {parent_commit_id}\nauthor ").into_bytes();
    commit_body.extend_from_slice(b"A\xffuthor <author@example.com> 7 +0130\n");
    commit_body.extend_from_slice(b"committer Committer <commit@example.com> 9 -0230\n");
    commit_body.extend_from_slice(b"encoding ISO-8859-1\n\nsource message \xff\n");
    let commit = GitObject::new(GitObjectKind::Commit, commit_body)?;
    let commit_id = *commit.id();
    let unreachable = GitObject::new(
        GitObjectKind::Commit,
        format!("tree {tree_id}\nauthor Hidden <hidden@example.com> 1 +0000\ncommitter Hidden <hidden@example.com> 1 +0000\n\nhidden\n").into_bytes(),
    )?;
    let unreachable_commit_id = *unreachable.id();
    let unreachable_blob = GitObject::new(GitObjectKind::Blob, b"hidden blob\n".to_vec())?;
    Ok(SourceGraph {
        objects: vec![
            blob,
            nested_tree,
            tree,
            parent,
            commit,
            unreachable,
            unreachable_blob,
        ],
        commit_id,
        tree_id,
        parent_commit_id,
        unreachable_commit_id,
    })
}

pub(super) fn expected_blob() -> Vec<u8> {
    let mut body = vec![b'x'; 64 * 1_024];
    body.extend_from_slice(b"source\x00body\xff\n");
    body
}
