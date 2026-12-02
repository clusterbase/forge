use super::*;

pub(super) async fn prove(
    recorded: &Arc<tokio::sync::Mutex<Option<RecordedRequest>>>,
    address: std::net::SocketAddr,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    recorded.lock().await.take();
    let workspace = tempfile::tempdir()?;
    let source = workspace.path().join("source");
    let target = workspace.path().join("target.git");
    let state = workspace.path().join("state");
    std::fs::create_dir(&state)?;
    initialize_source(&source, "main")?;
    std::fs::write(
        state.join("config.toml"),
        format!("server = {:?}\n", format!("http://{address}")),
    )?;
    std::fs::write(
        state.join("session.json"),
        r#"{"access_token":"cli-test-token","refresh_token":"test-refresh","expires_at":2000000000,"issuer":"https://accounts.clusterbase.ai"}"#,
    )?;

    let remote = format!("http://{address}/alice/recovery-project.git");
    let target_url = Url::from_file_path(&target)
        .map_err(|()| "temporary bare repository path is not absolute")?
        .to_string();
    let first = Command::new(env!("CARGO_BIN_EXE_forge"))
        .current_dir(&source)
        .env("FORGE_STATE_DIR", &state)
        .env_remove("FORGE_TOKEN")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", format!("url.{target_url}.insteadOf"))
        .env("GIT_CONFIG_VALUE_0", &remote)
        .args(["repo", "create", "recovery-project"])
        .output()?;
    assert!(
        !first.status.success(),
        "initial publication unexpectedly succeeded"
    );
    assert!(
        String::from_utf8(first.stderr)?
            .contains("rerun the same forge repo create command to retry publication")
    );
    assert_eq!(
        git_output(&["-C", path(&source)?, "config", "--get", "remote.origin.url"])?,
        remote
    );
    assert_eq!(
        git_output(&[
            "-C",
            path(&source)?,
            "config",
            "--get",
            "forge.creationRecoveryRemote",
        ])?,
        remote
    );
    assert!(
        recorded.lock().await.take().is_some(),
        "initial attempt did not create the Forge repository"
    );

    retry_publication(recorded, &source, &target, &state, &remote, &target_url).await
}

async fn retry_publication(
    recorded: &Arc<tokio::sync::Mutex<Option<RecordedRequest>>>,
    source: &std::path::Path,
    target: &std::path::Path,
    state: &std::path::Path,
    remote: &str,
    target_url: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    git(&["init", "--bare", path(target)?])?;
    std::fs::remove_file(state.join("session.json"))?;
    let retry = Command::new(env!("CARGO_BIN_EXE_forge"))
        .current_dir(source)
        .env("FORGE_STATE_DIR", state)
        .env_remove("FORGE_TOKEN")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", format!("url.{target_url}.insteadOf"))
        .env("GIT_CONFIG_VALUE_0", remote)
        .args(["repo", "create", "recovery-project"])
        .output()?;
    assert!(
        retry.status.success(),
        "forge repo create recovery failed: {}",
        String::from_utf8_lossy(&retry.stderr)
    );
    assert_eq!(
        String::from_utf8(retry.stdout)?,
        format!(
            "remote: {remote}\nsource: {}\npushed: main\n",
            source.display()
        )
    );
    assert!(
        recorded.lock().await.is_none(),
        "publication recovery called CreateRepository again"
    );
    assert_eq!(
        git_output(&["-C", path(target)?, "rev-parse", "refs/heads/main"])?,
        git_output(&["-C", path(source)?, "rev-parse", "HEAD"])?
    );
    assert!(
        !Command::new("git")
            .args([
                "-C",
                path(source)?,
                "config",
                "--get",
                "forge.creationRecoveryRemote",
            ])
            .status()?
            .success(),
        "successful publication left repository creation recovery state"
    );
    Ok(())
}

pub(super) async fn rejects_unproven_origins(
    recorded: &Arc<tokio::sync::Mutex<Option<RecordedRequest>>>,
    address: std::net::SocketAddr,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    recorded.lock().await.take();
    let workspace = tempfile::tempdir()?;
    let foreign_origin = workspace.path().join("foreign-origin");
    initialize_source(&foreign_origin, "main")?;
    git(&[
        "-C",
        path(&foreign_origin)?,
        "remote",
        "add",
        "origin",
        &format!("http://{address}/someone-else/rejected-source.git"),
    ])?;
    assert_source_rejected(
        address,
        &foreign_origin,
        "already has a Git remote named origin",
    )?;

    let alternate_push = workspace.path().join("alternate-push");
    initialize_source(&alternate_push, "main")?;
    let canonical = format!("http://{address}/alice/rejected-source.git");
    git(&[
        "-C",
        path(&alternate_push)?,
        "remote",
        "add",
        "origin",
        &canonical,
    ])?;
    git(&[
        "-C",
        path(&alternate_push)?,
        "config",
        "forge.creationRecoveryRemote",
        &canonical,
    ])?;
    git(&[
        "-C",
        path(&alternate_push)?,
        "config",
        "remote.origin.pushurl",
        "file:///tmp/unrelated.git",
    ])?;
    assert_source_rejected(
        address,
        &alternate_push,
        "multiple URLs or a separate push URL",
    )?;
    assert!(
        recorded.lock().await.is_none(),
        "rejected recovery preflight called CreateRepository"
    );
    Ok(())
}

pub(super) fn preserves_github_origin(
    address: std::net::SocketAddr,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let workspace = tempfile::tempdir()?;
    let source = workspace.path().join("source");
    let target = workspace.path().join("target.git");
    initialize_source(&source, "main")?;
    git(&["init", "--bare", path(&target)?])?;
    let github = "https://github.com/alice/project.git";
    git(&["-C", path(&source)?, "remote", "add", "origin", github])?;
    git(&[
        "-C",
        path(&source)?,
        "config",
        "branch.main.remote",
        "origin",
    ])?;
    git(&[
        "-C",
        path(&source)?,
        "config",
        "branch.main.merge",
        "refs/heads/main",
    ])?;
    let remote = format!("http://{address}/alice/alternate-project.git");
    let target_url = Url::from_file_path(&target).map_err(|()| "invalid target path")?;
    let output = Command::new(env!("CARGO_BIN_EXE_forge"))
        .current_dir(&source)
        .env("FORGE_STATE_DIR", workspace.path().join("state"))
        .env("FORGE_TOKEN", "cli-test-token")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", format!("url.{target_url}.insteadOf"))
        .env("GIT_CONFIG_VALUE_0", &remote)
        .args([
            "repo",
            "create",
            "alternate-project",
            "--remote",
            "forge",
            "--server",
            &format!("http://{address}"),
        ])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        git_output(&["-C", path(&source)?, "config", "remote.origin.url"])?,
        github
    );
    assert_eq!(
        git_output(&["-C", path(&source)?, "config", "remote.forge.url"])?,
        remote
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains(&format!("remote: {remote}")));
    assert_eq!(
        git_output(&["-C", path(&source)?, "config", "branch.main.remote"])?,
        "origin"
    );
    assert_eq!(
        git_output(&["-C", path(&target)?, "rev-parse", "refs/heads/main"])?,
        git_output(&["-C", path(&source)?, "rev-parse", "HEAD"])?
    );
    Ok(())
}

pub(super) async fn rejects_invalid_or_occupied_remote(
    recorded: &Arc<tokio::sync::Mutex<Option<RecordedRequest>>>,
    address: std::net::SocketAddr,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    recorded.lock().await.take();
    let workspace = tempfile::tempdir()?;
    let source = workspace.path().join("source");
    initialize_source(&source, "main")?;
    let existing = "https://github.com/alice/existing.git";
    git(&["-C", path(&source)?, "remote", "add", "forge", existing])?;
    for remote in ["forge", "bad name", "../escape"] {
        let output = Command::new(env!("CARGO_BIN_EXE_forge"))
            .current_dir(&source)
            .env("FORGE_STATE_DIR", workspace.path().join("state"))
            .env("FORGE_TOKEN", "cli-test-token")
            .args([
                "repo",
                "create",
                "rejected-source",
                "--remote",
                remote,
                "--server",
                &format!("http://{address}"),
            ])
            .output()?;
        assert!(!output.status.success(), "accepted remote {remote}");
    }
    assert_eq!(
        git_output(&["-C", path(&source)?, "config", "remote.forge.url"])?,
        existing
    );
    assert!(
        recorded.lock().await.is_none(),
        "preflight created a repository"
    );
    Ok(())
}

pub(super) async fn service_unavailable(
    recorded: &Arc<tokio::sync::Mutex<Option<RecordedRequest>>>,
    unavailable: &AtomicBool,
    address: std::net::SocketAddr,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    recorded.lock().await.take();
    unavailable.store(true, Ordering::Relaxed);
    let workspace = tempfile::tempdir()?;
    let source = workspace.path().join("source");
    initialize_source(&source, "main")?;
    let output = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_forge"))
            .current_dir(source)
            .env("FORGE_TOKEN", "cli-test-token")
            .args([
                "repo",
                "create",
                "project",
                "--server",
                &format!("http://{address}"),
                "--idempotency-key",
                IDEMPOTENCY_KEY,
            ])
            .output()
    })
    .await??;
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains(&format!("retry with --idempotency-key {IDEMPOTENCY_KEY}")));
    assert!(!stderr.contains("cli-test-token"));
    Ok(())
}

pub(super) fn handle_required(
    address: std::net::SocketAddr,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let workspace = tempfile::tempdir()?;
    let source = workspace.path().join("source");
    initialize_source(&source, "main")?;
    let output = Command::new(env!("CARGO_BIN_EXE_forge"))
        .current_dir(&source)
        .env("FORGE_TOKEN", "cli-test-token")
        .args([
            "repo",
            "create",
            "needs-handle",
            "--server",
            &format!("http://{address}"),
            "--idempotency-key",
            IDEMPOTENCY_KEY,
        ])
        .output()?;
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains(&format!("Open http://{address}/ with your Cluster account")));
    assert!(stderr.contains(&format!("--idempotency-key {IDEMPOTENCY_KEY}")));
    assert!(!stderr.contains("cli-test-token"));
    Ok(())
}
