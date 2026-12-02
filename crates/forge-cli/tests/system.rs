//! Opt-in workflows against a live Forge, using an explicitly installed CLI and real Git.
use axum as _;
use base64 as _;
use clap as _;
use forge_cli as _;
use forge_core as _;
use forge_objects as _;
use forge_protocol as _;
use getrandom as _;
use home as _;
use http_body_util as _;
use hyper as _;
use hyper_util as _;
use jiff as _;
use rustls as _;
use serde as _;
use serde_json as _;
use sha2 as _;
use thiserror as _;
use toml_edit as _;
use tonic as _;
use ureq as _;
use webbrowser as _;

use std::{env, error::Error, path::Path, process::Stdio, time::Duration};
use tokio::process::Command;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

struct Workflow {
    root: tempfile::TempDir,
    binary: String,
    server: String,
    token: String,
}

impl Workflow {
    fn new() -> TestResult<Self> {
        let server = required("FORGE_SERVER")?.trim_end_matches('/').to_owned();
        let url = url::Url::parse(&server)?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err("FORGE_SERVER must be a credential-free HTTP(S) URL".into());
        }
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("gitconfig"), "")?;
        Ok(Self {
            root,
            binary: std::fs::canonicalize(required("FORGE_BIN")?)?
                .to_str()
                .ok_or("FORGE_BIN must be UTF-8")?
                .to_owned(),
            server,
            token: required("FORGE_TOKEN")?,
        })
    }

    fn command(&self, program: &str, directory: &Path, authenticated: bool) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("PATH", env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.root.path())
            .env("XDG_CONFIG_HOME", self.root.path())
            .env("FORGE_STATE_DIR", self.root.path().join("state"))
            .env("GIT_CONFIG_GLOBAL", self.root.path().join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_AUTHOR_NAME", "Forge System Test")
            .env("GIT_AUTHOR_EMAIL", "forge-system@example.com")
            .env("GIT_COMMITTER_NAME", "Forge System Test")
            .env("GIT_COMMITTER_EMAIL", "forge-system@example.com")
            .current_dir(directory)
            .stdin(Stdio::null())
            .kill_on_drop(true);
        // Forward trust roots, never ambient credential helpers, tracing or OAuth state.
        if let Some(ca) = env::var_os("SSL_CERT_FILE") {
            command.env("SSL_CERT_FILE", &ca).env("GIT_SSL_CAINFO", ca);
        }
        if authenticated {
            let quoted_binary = self.binary.replace('\'', "'\\''");
            command
                .env("FORGE_TOKEN", &self.token)
                .env("GIT_CONFIG_COUNT", "2")
                .env("GIT_CONFIG_KEY_0", "credential.helper")
                .env(
                    "GIT_CONFIG_VALUE_0",
                    format!("!'{quoted_binary}' auth git-credential"),
                )
                .env("GIT_CONFIG_KEY_1", "credential.useHttpPath")
                .env("GIT_CONFIG_VALUE_1", "true");
        }
        command
    }

    async fn run(&self, command: &mut Command) -> TestResult<String> {
        let operation = format!(
            "{} {}",
            command.as_std().get_program().display(),
            command
                .as_std()
                .get_args()
                .take(2)
                .map(|arg| arg.display().to_string())
                .collect::<Vec<_>>()
                .join(" ")
        )
        .replace(&self.token, "[redacted]");
        let output = tokio::time::timeout(Duration::from_mins(1), command.output())
            .await
            .map_err(|_| format!("{operation} exceeded its 60-second deadline"))??;
        let stdout = String::from_utf8(output.stdout)?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stdout.contains(&self.token) || stderr.contains(&self.token) {
            return Err("workflow command exposed its credential".into());
        }
        if !output.status.success() {
            // Avoid printing command environments or upstream credential-bearing diagnostics.
            return Err(format!("{operation} failed with {}", output.status).into());
        }
        Ok(stdout.trim().to_owned())
    }

    async fn git(&self, directory: &Path, args: &[&str]) -> TestResult<String> {
        self.run(self.command("git", directory, true).args(args))
            .await
    }
}

fn required(name: &str) -> TestResult<String> {
    env::var(name)
        .ok()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("{name} is required").into())
}

#[test]
#[ignore = "requires FORGE_SERVER, FORGE_TOKEN, FORGE_BIN"]
fn repository_creation_and_atomic_push() -> TestResult {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(repository_workflow())
}

async fn repository_workflow() -> TestResult {
    let workflow = Workflow::new()?;
    let mini = env::var_os("FORGE_MINI_SOURCE")
        .map(std::fs::canonicalize)
        .transpose()?;
    let source = prepare_source(&workflow, mini.as_deref()).await?;
    let remote = create_repository(&workflow, &source).await?;
    let initial = workflow.git(&source, &["rev-parse", "HEAD"]).await?;
    workflow
        .git(workflow.root.path(), &["clone", &remote, "clone"])
        .await?;
    let clone = workflow.root.path().join("clone");
    assert_eq!(workflow.git(&clone, &["rev-parse", "HEAD"]).await?, initial);
    verify_unauthenticated(&workflow, &remote).await?;
    verify_atomic_pushes(&workflow, &source, &clone, &initial).await
}

async fn prepare_source(
    workflow: &Workflow,
    mini: Option<&Path>,
) -> TestResult<std::path::PathBuf> {
    let root = workflow.root.path();
    let source = root.join("source");
    if let Some(mini) = mini {
        // A partial source must be hydrated separately, without modifying the original here.
        let partial = workflow
            .run(
                workflow
                    .command("git", mini, false)
                    .args(["config", "--local", "--list"]),
            )
            .await?;
        if partial
            .lines()
            .any(|line| line.contains(".promisor=") || line.starts_with("extensions.partialclone="))
            || workflow
                .git(mini, &["rev-parse", "--is-shallow-repository"])
                .await?
                != "false"
        {
            return Err("FORGE_MINI_SOURCE must be a complete, non-shallow clone; hydrate a disposable copy first".into());
        }
        workflow
            .run(
                workflow
                    .command("git", root, false)
                    .args(["clone", "--no-local", "--no-hardlinks", "--"])
                    .arg(mini)
                    .arg(&source),
            )
            .await?;
        workflow
            .git(&source, &["remote", "remove", "origin"])
            .await?;
    } else {
        workflow
            .git(root, &["init", "--initial-branch=main", "source"])
            .await?;
    }
    workflow.git(&source, &["branch", "-M", "main"]).await?;
    let proof = source.join("FORGE_SYSTEM_PROOF.txt");
    // A tracked symlink can point back into the original checkout, even after cloning.
    match std::fs::remove_file(&proof) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    std::fs::write(proof, "Forge repository creation proof\n")?;
    workflow
        .git(&source, &["add", "--", "FORGE_SYSTEM_PROOF.txt"])
        .await?;
    workflow
        .git(&source, &["commit", "-m", "Initial Forge system proof"])
        .await?;
    Ok(source)
}

async fn create_repository(workflow: &Workflow, source: &Path) -> TestResult<String> {
    let key = uuid::Uuid::new_v4().to_string();
    let name = format!("system-{key}");
    let created = workflow
        .run(workflow.command(&workflow.binary, source, true).args([
            "repo",
            "create",
            &name,
            "--server",
            &workflow.server,
            "--idempotency-key",
            &key,
        ]))
        .await?;
    let repository = created
        .lines()
        .find_map(|line| line.strip_prefix("repository: "))
        .ok_or("creation output is missing the repository UUID")?;
    uuid::Uuid::parse_str(repository)?;
    let remote = created
        .lines()
        .find_map(|line| line.strip_prefix("remote: "))
        .ok_or("creation output is missing the Git remote")?;
    let owner = remote
        .strip_prefix(&format!("{}/", workflow.server))
        .and_then(|path| path.strip_suffix(&format!("/{name}.git")))
        .ok_or("repository remote has the wrong origin or repository name")?;
    forge_core::ActorHandle::new(owner.to_owned())?;
    assert_eq!(
        workflow
            .git(source, &["remote", "get-url", "origin"])
            .await?,
        remote
    );

    Ok(remote.to_owned())
}

async fn verify_unauthenticated(workflow: &Workflow, remote: &str) -> TestResult {
    // The same endpoint just served an authenticated clone. Require an explicit auth denial,
    // not merely a failed command (which could be a timeout or network outage).
    let denied = tokio::time::timeout(
        Duration::from_mins(1),
        workflow
            .command("git", workflow.root.path(), false)
            .env("LC_ALL", "C")
            .args(["ls-remote", remote])
            .output(),
    )
    .await
    .map_err(|_| "unauthenticated Git discovery exceeded its 60-second deadline")??;
    assert!(
        !denied.status.success(),
        "unauthenticated discovery succeeded"
    );
    let error = String::from_utf8_lossy(&denied.stderr);
    assert!(
        error.contains("terminal prompts disabled")
            || error.contains("401")
            || error.contains("403"),
        "discovery failed without an authentication denial"
    );

    Ok(())
}

async fn verify_atomic_pushes(
    workflow: &Workflow,
    source: &Path,
    clone: &Path,
    initial: &str,
) -> TestResult {
    std::fs::write(
        source.join("FORGE_SYSTEM_PROOF.txt"),
        "Atomic Forge update\n",
    )?;
    workflow
        .git(source, &["add", "--", "FORGE_SYSTEM_PROOF.txt"])
        .await?;
    workflow
        .git(
            source,
            &["commit", "-m", "Update two Forge refs atomically"],
        )
        .await?;
    let updated = workflow.git(source, &["rev-parse", "HEAD"]).await?;
    workflow
        .git(
            source,
            &[
                "push",
                "--atomic",
                "origin",
                "main",
                &format!("{initial}:refs/heads/mirror"),
            ],
        )
        .await?;
    verify_remote(workflow, source, "main", &updated).await?;
    verify_remote(workflow, source, "mirror", initial).await?;
    workflow
        .git(
            source,
            &[
                "push",
                "--atomic",
                "origin",
                &format!("{initial}:refs/heads/archive"),
                &format!("{updated}:refs/heads/release"),
            ],
        )
        .await?;
    verify_remote(workflow, source, "archive", initial).await?;
    verify_remote(workflow, source, "release", &updated).await?;
    workflow
        .git(clone, &["fetch", "origin", "main", "mirror"])
        .await?;
    assert_eq!(
        workflow.git(clone, &["rev-parse", "origin/main"]).await?,
        updated
    );
    assert_eq!(
        workflow.git(clone, &["rev-parse", "origin/mirror"]).await?,
        initial
    );
    workflow.git(clone, &["fsck", "--full"]).await?;
    Ok(())
}

async fn verify_remote(
    workflow: &Workflow,
    source: &Path,
    branch: &str,
    expected: &str,
) -> TestResult {
    let reference = format!("refs/heads/{branch}");
    let found = workflow
        .git(source, &["ls-remote", "origin", &reference])
        .await?;
    assert_eq!(found, format!("{expected}\t{reference}"));
    Ok(())
}

#[test]
fn partial_source_is_rejected_before_clone_or_remote_creation() -> TestResult {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let workflow = test_workflow()?;
            let mini = workflow.root.path().join("mini");
            workflow
                .git(workflow.root.path(), &["init", "mini"])
                .await?;
            workflow
                .git(&mini, &["config", "remote.origin.promisor", "true"])
                .await?;
            let before = std::fs::read(mini.join(".git/config"))?;
            let result = prepare_source(&workflow, Some(&mini)).await;
            let Err(error) = result else {
                return Err("partial source was accepted".into());
            };
            assert!(error.to_string().contains("complete, non-shallow clone"));
            assert!(!workflow.root.path().join("source").exists());
            assert_eq!(std::fs::read(mini.join(".git/config"))?, before);
            Ok(())
        })
}

fn test_workflow() -> TestResult<Workflow> {
    let root = tempfile::tempdir()?;
    std::fs::write(root.path().join("gitconfig"), "")?;
    Ok(Workflow {
        root,
        binary: "unused-forge".to_owned(),
        server: "https://unused.example.test".to_owned(),
        token: "unused-test-token".to_owned(),
    })
}

#[cfg(unix)]
#[test]
fn tracked_proof_symlink_cannot_modify_the_original() -> TestResult {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let workflow = test_workflow()?;
            let root = workflow.root.path();
            workflow
                .git(root, &["init", "--initial-branch=main", "mini"])
                .await?;
            let mini = root.join("mini");
            let original = mini.join("original.txt");
            std::fs::write(&original, "original contents")?;
            std::os::unix::fs::symlink(&original, mini.join("FORGE_SYSTEM_PROOF.txt"))?;
            workflow
                .git(&mini, &["add", "original.txt", "FORGE_SYSTEM_PROOF.txt"])
                .await?;
            workflow
                .git(&mini, &["commit", "-m", "Symlink fixture"])
                .await?;
            let before = workflow.git(&mini, &["status", "--porcelain"]).await?;
            let prepared = prepare_source(&workflow, Some(&mini)).await;
            assert_eq!(std::fs::read_to_string(original)?, "original contents");
            let source = prepared?;
            assert_eq!(
                workflow.git(&mini, &["status", "--porcelain"]).await?,
                before
            );
            assert!(
                std::fs::symlink_metadata(source.join("FORGE_SYSTEM_PROOF.txt"))?
                    .file_type()
                    .is_file()
            );
            Ok(())
        })
}
