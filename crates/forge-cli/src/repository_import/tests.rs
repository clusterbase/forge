use super::*;

#[test]
fn normal_and_bare_repositories_have_the_same_inventory() -> Result<(), Box<dyn Error>> {
    let workspace = tempfile::tempdir()?;
    let source = workspace.path().join("source");
    git(
        workspace.path(),
        &["init", "--initial-branch=main", "source"],
        None,
        "init",
    )?;
    std::fs::write(source.join("README.md"), "hello\n")?;
    git(&source, &["add", "README.md"], None, "add")?;
    git(
        &source,
        &[
            "-c",
            "user.name=Forge",
            "-c",
            "user.email=forge@example.com",
            "commit",
            "-m",
            "initial",
        ],
        None,
        "commit",
    )?;
    git(&source, &["tag", "v1"], None, "tag")?;
    let bare = workspace.path().join("bare.git");
    git(
        workspace.path(),
        &[
            "clone",
            "--mirror",
            source.to_str().ok_or("path is not UTF-8")?,
            bare.to_str().ok_or("path is not UTF-8")?,
        ],
        None,
        "mirror clone",
    )?;
    let normal = SourceRepository::open(&source)?.inventory()?;
    let mirror = SourceRepository::open(&bare)?.inventory()?;
    assert_eq!(normal.snapshot_checksum, mirror.snapshot_checksum);
    assert_eq!(normal.objects.len(), mirror.objects.len());
    assert_eq!(normal.refs.len(), 2);
    let repeated = vec![normal.objects[0].id; 10_000];
    assert_eq!(normal.source.object_specs(&repeated)?.len(), repeated.len());
    assert_eq!(
        normal.source.segment(&normal.objects)?,
        mirror.source.segment(&mirror.objects)?
    );
    Ok(())
}

#[test]
fn partial_clone_is_hydrated_in_bounded_fetches() -> Result<(), Box<dyn Error>> {
    let (_workspace, partial) = shallow_partial_clone()?;
    let parent = git(
        &partial,
        &["rev-parse", "refs/heads/renamed-main"],
        None,
        "read parent",
    )?;
    let mut main_tree = String::from("refs/heads/renamed-main^");
    main_tree.push('{');
    main_tree.push_str("tree");
    main_tree.push('}');
    let tree = git(&partial, &["rev-parse", &main_tree], None, "read tree")?;
    let local_commit = git(
        &partial,
        &[
            "-c",
            "user.name=Forge",
            "-c",
            "user.email=forge@example.com",
            "commit-tree",
            tree.trim(),
            "-p",
            parent.trim(),
            "-m",
            "local only",
        ],
        None,
        "create local-only commit",
    )?;
    git(
        &partial,
        &["update-ref", "refs/heads/local", local_commit.trim()],
        None,
        "create local-only branch",
    )?;
    let missing = git(
        &partial,
        &["rev-list", "--objects", "--all", "--missing=print"],
        None,
        "inspect promised objects",
    )?;
    assert!(missing.lines().any(|line| line.starts_with('?')));
    assert_eq!(
        git(
            &partial,
            &["rev-parse", "--is-shallow-repository"],
            None,
            "inspect shallow history",
        )?
        .trim(),
        "true"
    );

    let inventory = SourceRepository::open(&partial)?.inventory()?;

    assert_eq!(inventory.refs.len(), 2);
    assert!(
        inventory
            .objects
            .iter()
            .any(|object| object.id.to_string() == local_commit.trim())
    );
    let missing = git(
        &partial,
        &["rev-list", "--objects", "--all", "--missing=print"],
        None,
        "inspect hydrated objects",
    )?;
    assert!(!missing.lines().any(|line| line.starts_with('?')));
    assert_eq!(
        git(
            &partial,
            &["rev-parse", "--is-shallow-repository"],
            None,
            "inspect completed history",
        )?
        .trim(),
        "false"
    );
    Ok(())
}

fn shallow_partial_clone() -> Result<(tempfile::TempDir, PathBuf), Box<dyn Error>> {
    let workspace = tempfile::tempdir()?;
    let source = workspace.path().join("source");
    git(
        workspace.path(),
        &["init", "--initial-branch=main", "source"],
        None,
        "init",
    )?;
    std::fs::write(source.join("large.txt"), "promised content\n".repeat(8_192))?;
    git(&source, &["add", "large.txt"], None, "add")?;
    git(
        &source,
        &[
            "-c",
            "user.name=Forge",
            "-c",
            "user.email=forge@example.com",
            "commit",
            "-m",
            "partial source",
        ],
        None,
        "commit",
    )?;
    std::fs::write(
        source.join("large.txt"),
        "new promised content\n".repeat(8_192),
    )?;
    git(&source, &["add", "large.txt"], None, "add update")?;
    git(
        &source,
        &[
            "-c",
            "user.name=Forge",
            "-c",
            "user.email=forge@example.com",
            "commit",
            "-m",
            "update partial source",
        ],
        None,
        "commit update",
    )?;
    let origin = workspace.path().join("origin.git");
    git(
        workspace.path(),
        &[
            "clone",
            "--bare",
            source.to_str().ok_or("path is not UTF-8")?,
            origin.to_str().ok_or("path is not UTF-8")?,
        ],
        None,
        "create origin",
    )?;
    git(
        &origin,
        &["config", "uploadpack.allowFilter", "true"],
        None,
        "allow partial clone",
    )?;
    let partial = workspace.path().join("partial.git");
    let origin_url = format!("file://{}", origin.display());
    git(
        workspace.path(),
        &[
            "clone",
            "--bare",
            "--depth=1",
            "--filter=blob:none",
            &origin_url,
            partial.to_str().ok_or("path is not UTF-8")?,
        ],
        None,
        "partial clone",
    )?;
    rename_shallow_branch(&partial)?;
    Ok((workspace, partial))
}

fn rename_shallow_branch(repository: &Path) -> Result<(), Box<dyn Error>> {
    git(
        repository,
        &["branch", "-m", "main", "renamed-main"],
        None,
        "rename shallow branch",
    )?;
    Ok(())
}

#[test]
fn import_attempt_identity_is_repository_scoped_and_retry_stable() -> Result<(), Box<dyn Error>> {
    let server = ForgeServerOrigin::parse("https://forge.example")?;
    let first_repository = Uuid::from_u128(1);
    let second_repository = Uuid::from_u128(2);
    let snapshot = [0x5a; 32];

    let first = import_attempt_uuid(&server, first_repository, &snapshot, 0);
    assert_eq!(
        first,
        import_attempt_uuid(&server, first_repository, &snapshot, 0)
    );
    assert_ne!(
        first,
        import_attempt_uuid(&server, second_repository, &snapshot, 0)
    );
    assert_ne!(
        first,
        import_attempt_uuid(&server, first_repository, &snapshot, 1)
    );
    let name = RepositoryName::new("project".to_owned())?;
    assert_eq!(
        repository_creation_uuid(&server, &name, "main"),
        repository_creation_uuid(&server, &name, "main")
    );
    assert_ne!(
        repository_creation_uuid(&server, &RepositoryName::new("a".to_owned())?, "bc"),
        repository_creation_uuid(&server, &RepositoryName::new("ab".to_owned())?, "c")
    );
    Ok(())
}

#[test]
fn snapshot_identity_includes_the_complete_reachable_inventory() -> Result<(), Box<dyn Error>> {
    let default_ref = GitRefName::new("refs/heads/main".to_owned())?;
    let root = GitObjectId::from_sha1([1; 20]);
    let refs = [SourceRef {
        name: default_ref.clone(),
        object_id: root,
    }];
    let root_object = ObjectSpec {
        id: root,
        kind: GitObjectKind::Commit,
        size: 100,
    };
    let completed_parent = ObjectSpec {
        id: GitObjectId::from_sha1([2; 20]),
        kind: GitObjectKind::Commit,
        size: 90,
    };

    assert_ne!(
        snapshot_checksum(&default_ref, &refs, std::slice::from_ref(&root_object)),
        snapshot_checksum(&default_ref, &refs, &[root_object, completed_parent])
    );
    Ok(())
}
