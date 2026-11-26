use std::{error::Error, path::Path, process::Command};

use super::*;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

#[test]
fn merge_trees_match_real_git_for_text_renames_modes_and_gitlinks() -> TestResult {
    for scenario in ["text", "rename", "mode", "gitlink"] {
        prove_merge_matches_git(scenario)?;
    }
    Ok(())
}

fn prove_merge_matches_git(scenario: &str) -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    git(root, &["init", "-b", "main"])?;
    std::fs::write(
        root.join("file"),
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\n",
    )?;
    commit(root, "base")?;
    let base = git(root, &["rev-parse", "HEAD"])?;
    git(root, &["checkout", "-b", "feature"])?;
    match scenario {
        "rename" => {
            git(root, &["mv", "file", "renamed"])?;
        }
        "mode" => {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(root.join("file"), std::fs::Permissions::from_mode(0o755))?;
            git(root, &["add", "file"])?;
        }
        "gitlink" => {
            git(
                root,
                &[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("160000,{base},module"),
                ],
            )?;
        }
        _ => std::fs::write(
            root.join("file"),
            "ONE\ntwo\nthree\nfour\nfive\nsix\nseven\n",
        )?,
    }
    // Preserve the explicitly staged executable mode and gitlink.
    if scenario == "mode" || scenario == "gitlink" {
        git(root, &["commit", "-m", "feature"])?;
    } else {
        commit(root, "feature")?;
    }
    let head = git(root, &["rev-parse", "HEAD"])?;
    git(root, &["checkout", "main"])?;
    std::fs::write(
        root.join("file"),
        "one\ntwo\nthree\nfour\nfive\nsix\nSEVEN\n",
    )?;
    commit(root, "target")?;
    let target = git(root, &["rev-parse", "HEAD"])?;
    let expected = git(root, &["merge-tree", "--write-tree", &target, &head])?;
    let objects = read_objects(root)?;
    let merged = merge_commits(
        tempfile::tempdir()?.path(),
        &objects,
        target.parse()?,
        head.parse()?,
    )?;
    let commit = crate::parse_commit(merged.last().ok_or("merge commit")?.data())?;
    assert_eq!(commit.tree_id().to_string(), expected, "{scenario}");
    assert_eq!(commit.parent_ids(), &[target.parse()?, head.parse()?]);
    let repeated = merge_commits(
        tempfile::tempdir()?.path(),
        &objects,
        target.parse()?,
        head.parse()?,
    )?;
    assert_eq!(
        merged.last().map(GitObject::id),
        repeated.last().map(GitObject::id)
    );
    let repository = Repository::open(root)?;
    let odb = repository.odb()?;
    for object in merged {
        odb.write(object_type(object.kind()), object.data())?;
    }
    git(root, &["fsck", "--full"])?;
    Ok(())
}

#[test]
fn conflicts_reject_text_binary_delete_modify_and_unrelated_histories() -> TestResult {
    for scenario in ["text", "binary", "delete", "unrelated"] {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        git(root, &["init", "-b", "main"])?;
        std::fs::write(root.join("file"), "base\n")?;
        commit(root, "base")?;
        git(root, &["checkout", "-b", "feature"])?;
        std::fs::write(
            root.join("file"),
            if scenario == "binary" {
                "head\0"
            } else {
                "head\n"
            },
        )?;
        commit(root, "head")?;
        let head = git(root, &["rev-parse", "HEAD"])?;
        if scenario == "unrelated" {
            git(root, &["checkout", "--orphan", "other"])?;
        } else {
            git(root, &["checkout", "main"])?;
        }
        if scenario == "delete" {
            std::fs::remove_file(root.join("file"))?;
        } else {
            std::fs::write(
                root.join("file"),
                if scenario == "binary" {
                    "target\0"
                } else {
                    "target\n"
                },
            )?;
        }
        commit(root, "target")?;
        let target = git(root, &["rev-parse", "HEAD"])?;
        let result = merge_commits(
            tempfile::tempdir()?.path(),
            &read_objects(root)?,
            target.parse()?,
            head.parse()?,
        );
        assert!(
            matches!(result, Err(MergeError::Conflict)),
            "{scenario}: {result:?}"
        );
    }
    Ok(())
}

#[test]
fn tracked_merge_attributes_match_real_git() -> TestResult {
    for attribute in ["-merge", "merge=union"] {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        git(root, &["init", "-b", "main"])?;
        std::fs::write(root.join(".gitattributes"), format!("file {attribute}\n"))?;
        std::fs::write(root.join("file"), "one\ntwo\nthree\nfour\nfive\n")?;
        commit(root, "base")?;
        git(root, &["checkout", "-b", "feature"])?;
        std::fs::write(root.join("file"), "ONE\ntwo\nthree\nfour\nfive\n")?;
        commit(root, "head")?;
        let head = git(root, &["rev-parse", "HEAD"])?;
        git(root, &["checkout", "main"])?;
        let target_text = if attribute == "-merge" {
            "one\ntwo\nthree\nfour\nFIVE\n"
        } else {
            "different\ntwo\nthree\nfour\nfive\n"
        };
        std::fs::write(root.join("file"), target_text)?;
        commit(root, "target")?;
        let target = git(root, &["rev-parse", "HEAD"])?;
        let expected = git(root, &["merge-tree", "--write-tree", &target, &head]);
        let actual = merge_commits(
            tempfile::tempdir()?.path(),
            &read_objects(root)?,
            target.parse()?,
            head.parse()?,
        );
        if attribute == "-merge" {
            assert!(expected.is_err());
            assert!(matches!(actual, Err(MergeError::Conflict)), "{actual:?}");
        } else {
            let merged = actual?;
            let commit = crate::parse_commit(merged.last().ok_or("merge commit")?.data())?;
            assert_eq!(commit.tree_id().to_string(), expected?);
        }
    }
    Ok(())
}

fn read_objects(root: &Path) -> TestResult<Vec<GitObject>> {
    let repository = Repository::open(root)?;
    let odb = repository.odb()?;
    let mut ids = Vec::new();
    odb.foreach(|id| {
        ids.push(*id);
        true
    })?;
    ids.into_iter()
        .map(|id| {
            let object = odb.read(id)?;
            let kind = match object.kind() {
                ObjectType::Commit => GitObjectKind::Commit,
                ObjectType::Tree => GitObjectKind::Tree,
                ObjectType::Blob => GitObjectKind::Blob,
                _ => return Err("unexpected test object".into()),
            };
            Ok(GitObject::new(kind, object.data().to_vec())?)
        })
        .collect()
}

#[test]
fn host_attributes_cannot_change_merge_results() -> TestResult {
    if std::env::var_os("FORGE_TEST_HOST_ATTRIBUTES").is_some() {
        prove_merge_matches_git("text")?;
        conflicts_reject_text_binary_delete_modify_and_unrelated_histories()?;
        return Ok(());
    }
    let directory = tempfile::tempdir()?;
    std::fs::create_dir(directory.path().join("git"))?;
    for rule in ["file -merge\n", "file merge=union\n"] {
        std::fs::write(directory.path().join("git/attributes"), rule)?;
        let output = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "merge::tests::host_attributes_cannot_change_merge_results",
            ])
            .env("FORGE_TEST_HOST_ATTRIBUTES", "1")
            .env("XDG_CONFIG_HOME", directory.path())
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
    Ok(())
}

fn commit(root: &Path, message: &str) -> TestResult {
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-m", message])?;
    Ok(())
}

fn git(root: &Path, args: &[&str]) -> TestResult<String> {
    let result = Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "user.name=Forge Test",
            "-c",
            "user.email=forge@example.com",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.attributesFile=/dev/null",
        ])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()?;
    if !result.status.success() {
        return Err(format!("git {args:?}: {}", String::from_utf8_lossy(&result.stderr)).into());
    }
    Ok(String::from_utf8(result.stdout)?.trim().to_owned())
}

#[test]
fn oversized_merge_input_is_rejected_before_creating_a_scratch_repository() -> TestResult {
    let directory = tempfile::tempdir()?;
    let objects = (0..9)
        .map(|_| {
            GitObject::new(
                GitObjectKind::Blob,
                vec![b'x'; usize::try_from(crate::MAX_GIT_OBJECT_BYTES)?],
            )
            .map_err(Into::into)
        })
        .collect::<TestResult<Vec<_>>>()?;
    let id = GitObjectId::from_sha1([1; 20]);
    assert!(matches!(
        merge_commits(directory.path(), &objects, id, id),
        Err(MergeError::Limit)
    ));
    assert!(directory.path().read_dir()?.next().is_none());
    Ok(())
}
