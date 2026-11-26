use std::{
    error::Error,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};

use forge_core::{ActorHandle, RepositoryName};
use url::Url;

use crate::server_url::ForgeServerOrigin;

const CREATION_RECOVERY_REMOTE: &str = "forge.creationRecoveryRemote";

pub(super) struct LocalRepository {
    root: PathBuf,
    branch: String,
    remote_url: Option<String>,
    remote_name: String,
    creation_recovery_remote: Option<String>,
}

impl LocalRepository {
    pub(super) fn open(source: &Path, remote_name: &str) -> Result<Self, Box<dyn Error>> {
        if remote_name.is_empty() || remote_name.starts_with('-') {
            return Err(std::io::Error::other("invalid Git remote name").into());
        }
        git(
            source,
            [
                "check-ref-format",
                &format!("refs/remotes/{remote_name}/probe"),
            ],
            "validate Git remote name",
        )?;
        let root = git_output(
            source,
            ["rev-parse", "--show-toplevel"],
            "find repository root",
        )?;
        let root = PathBuf::from(root);
        let branch = git_output(
            &root,
            ["symbolic-ref", "--quiet", "--short", "HEAD"],
            "read current branch",
        )?;
        git_output(
            &root,
            ["rev-parse", "--verify", "HEAD^{commit}"],
            "read current commit",
        )?;
        let remotes = git_output(&root, ["remote"], "list Git remotes")?;
        let has_remote = remotes.lines().any(|remote| remote == remote_name);
        let remote_urls = git_config_values(
            &root,
            &format!("remote.{remote_name}.url"),
            "read remote URLs",
            false,
        )?;
        let push_urls = git_config_values(
            &root,
            &format!("remote.{remote_name}.pushurl"),
            "read remote push URLs",
            false,
        )?;
        let remote_url = match (has_remote, remote_urls.as_slice(), push_urls.is_empty()) {
            (false, [], true) => None,
            (true, [origin], true) => Some(origin.clone()),
            _ => {
                return Err(std::io::Error::other(format!(
                    "{} has a Git remote named {remote_name} with multiple URLs or a separate push URL",
                    root.display()
                ))
                .into());
            }
        };
        let recovery_remotes = git_config_values(
            &root,
            CREATION_RECOVERY_REMOTE,
            "read repository creation recovery state",
            true,
        )?;
        let creation_recovery_remote = match recovery_remotes.as_slice() {
            [] => None,
            [remote] => Some(remote.clone()),
            _ => {
                return Err(std::io::Error::other(
                    "repository creation recovery state has multiple remote URLs",
                )
                .into());
            }
        };
        Ok(Self {
            root,
            branch,
            remote_url,
            remote_name: remote_name.to_owned(),
            creation_recovery_remote,
        })
    }

    pub(super) fn branch(&self) -> &str {
        &self.branch
    }

    pub(super) fn publication_retry(
        &self,
        server: &ForgeServerOrigin,
        name: &RepositoryName,
    ) -> Result<Option<Url>, Box<dyn Error>> {
        let Some(origin) = &self.remote_url else {
            return Ok(None);
        };
        if self.creation_recovery_remote.as_ref() != Some(origin) {
            return Err(self.remote_conflict());
        }
        let remote = Url::parse(origin).ok();
        let identity = remote.as_ref().and_then(|remote| {
            (remote.as_str() == origin && remote.origin() == server.as_url().origin())
                .then(|| forge_repository_identity(remote).ok())
                .flatten()
        });
        if !matches!(identity, Some((_, remote_name)) if remote_name == *name) {
            return Err(self.remote_conflict());
        }
        Ok(remote)
    }

    pub(super) fn publish(
        self,
        remote: &Url,
        output: &mut impl Write,
    ) -> Result<(), Box<dyn Error>> {
        if self.remote_url.is_none() {
            git(
                &self.root,
                ["remote", "add", &self.remote_name, remote.as_str()],
                "add Git remote",
            )?;
            git(
                &self.root,
                [
                    "config",
                    "--local",
                    CREATION_RECOVERY_REMOTE,
                    remote.as_str(),
                ],
                "record repository creation recovery state",
            )?;
        } else if self.remote_url.as_deref() != Some(remote.as_str())
            || self.creation_recovery_remote.as_deref() != Some(remote.as_str())
        {
            return Err(self.remote_conflict());
        }
        let upstream = git_config_values(
            &self.root,
            &format!("branch.{}.remote", self.branch),
            "read branch upstream",
            false,
        )?;
        git(
            &self.root,
            [
                "push",
                if upstream.is_empty() {
                    "--set-upstream"
                } else {
                    "--"
                },
                &self.remote_name,
                &self.branch,
            ],
            "push the current branch; repository creation succeeded and the Git remote is configured; rerun the same forge repo create command to retry publication",
        )?;
        git(
            &self.root,
            ["config", "--local", "--unset-all", CREATION_RECOVERY_REMOTE],
            "clear repository creation recovery state",
        )?;
        writeln!(output, "source: {}", self.root.display())?;
        writeln!(output, "pushed: {}", self.branch)?;
        Ok(())
    }

    fn remote_conflict(&self) -> Box<dyn Error> {
        std::io::Error::other(format!(
            "{} already has a Git remote named {}",
            self.root.display(),
            self.remote_name
        ))
        .into()
    }
}

pub(super) fn forge_repository(
    source: &Path,
    server: &ForgeServerOrigin,
) -> Result<(ActorHandle, RepositoryName), Box<dyn Error>> {
    let root = git_output(
        source,
        ["rev-parse", "--show-toplevel"],
        "find repository root",
    )?;
    let root = Path::new(&root);
    let remote_names = git_output(root, ["remote"], "list Git remotes")?;
    let mut forge_remotes = Vec::new();
    let mut invalid_forge_remote = None;
    for name in remote_names.lines() {
        let value = git_output(root, ["remote", "get-url", name], "read a Git remote URL")?;
        let Ok(remote) = Url::parse(&value) else {
            continue;
        };
        if remote.origin() != server.as_url().origin() {
            continue;
        }
        match forge_repository_identity(&remote) {
            Ok(identity) => forge_remotes.push((name, identity)),
            Err(()) => invalid_forge_remote = Some(name),
        }
    }
    if let Some((_, identity)) = forge_remotes
        .iter()
        .find(|(name, _)| *name == "origin")
        .or_else(|| (forge_remotes.len() == 1).then(|| &forge_remotes[0]))
    {
        return Ok(identity.clone());
    }
    if forge_remotes.len() > 1 {
        return Err(std::io::Error::other(
            "multiple remotes belong to the configured Forge server; use --repo OWNER/REPOSITORY",
        )
        .into());
    }
    if let Some(name) = invalid_forge_remote {
        return Err(std::io::Error::other(format!(
            "remote '{name}' has an obsolete or invalid Forge URL; expected {}/OWNER/REPOSITORY.git",
            server.as_str().trim_end_matches('/')
        ))
        .into());
    }
    Err(std::io::Error::other(
        "no Git remote belongs to the configured Forge server; use --repo OWNER/REPOSITORY",
    )
    .into())
}

pub(super) fn repository_identity(
    matches: &clap::ArgMatches,
    server: &ForgeServerOrigin,
) -> Result<(ActorHandle, RepositoryName), Box<dyn Error>> {
    if let Some(repository) = matches.get_one::<String>("repo") {
        let (owner, name) = repository
            .split_once('/')
            .filter(|(_, name)| !name.contains('/'))
            .ok_or_else(|| std::io::Error::other("--repo must use OWNER/REPOSITORY"))?;
        return Ok((
            ActorHandle::new(owner.to_owned())?,
            RepositoryName::new(name.to_owned())?,
        ));
    }
    forge_repository(Path::new("."), server)
}

pub(super) fn current_branch(source: &Path) -> Result<Option<String>, Box<dyn Error>> {
    let root = git_output(
        source,
        ["rev-parse", "--show-toplevel"],
        "find repository root",
    )?;
    let output = Command::new("git")
        .arg("-C")
        .arg(&root)
        .args(["symbolic-ref", "--quiet", "--short", "HEAD"])
        .output()?;
    if output.status.success() {
        return String::from_utf8(output.stdout)
            .map(|branch| Some(branch.trim().to_owned()))
            .map_err(Into::into);
    }
    if output.status.code() == Some(1) {
        return Ok(None);
    }
    let detail = String::from_utf8_lossy(&output.stderr);
    Err(std::io::Error::other(format!("could not read current branch: {}", detail.trim())).into())
}

fn forge_repository_identity(remote: &Url) -> Result<(ActorHandle, RepositoryName), ()> {
    if !remote.username().is_empty()
        || remote.password().is_some()
        || remote.query().is_some()
        || remote.fragment().is_some()
    {
        return Err(());
    }
    let segments = remote.path_segments().ok_or(())?.collect::<Vec<_>>();
    if segments.len() != 2 {
        return Err(());
    }
    let name = segments[1].strip_suffix(".git").ok_or(())?;
    Ok((
        ActorHandle::new(segments[0].to_owned()).map_err(|_| ())?,
        RepositoryName::new(name.to_owned()).map_err(|_| ())?,
    ))
}

fn git<const N: usize>(
    repository: &Path,
    arguments: [&str; N],
    action: &str,
) -> Result<(), Box<dyn Error>> {
    git_command(repository, arguments, action).map(|_| ())
}

fn git_output<const N: usize>(
    repository: &Path,
    arguments: [&str; N],
    action: &str,
) -> Result<String, Box<dyn Error>> {
    let output = git_command(repository, arguments, action)?;
    String::from_utf8(output.stdout)
        .map(|value| value.trim().to_owned())
        .map_err(Into::into)
}

fn git_config_values(
    repository: &Path,
    key: &str,
    action: &str,
    local_only: bool,
) -> Result<Vec<String>, Box<dyn Error>> {
    let mut command = Command::new("git");
    command.arg("-C").arg(repository).arg("config");
    if local_only {
        command.arg("--local");
    }
    let output = command.args(["--null", "--get-all", key]).output()?;
    if output.status.code() == Some(1) {
        return Ok(Vec::new());
    }
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        return Err(std::io::Error::other(format!("could not {action}: {}", detail.trim())).into());
    }
    output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|value| !value.is_empty())
        .map(|value| String::from_utf8(value.to_vec()).map_err(Into::into))
        .collect()
}

fn git_command<const N: usize>(
    repository: &Path,
    arguments: [&str; N],
    action: &str,
) -> Result<std::process::Output, Box<dyn Error>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(arguments)
        .output()?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        return Err(std::io::Error::other(format!("could not {action}: {}", detail.trim())).into());
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_failure_does_not_render_the_branch_as_a_shell_command() -> Result<(), Box<dyn Error>> {
        let workspace = tempfile::tempdir()?;
        let source = workspace.path().join("source");
        git(
            workspace.path(),
            ["init", "--initial-branch=feature;touch", "source"],
            "initialize",
        )?;
        git(
            &source,
            ["config", "user.name", "Forge Test"],
            "configure name",
        )?;
        git(
            &source,
            ["config", "user.email", "forge@example.test"],
            "configure email",
        )?;
        std::fs::write(source.join("README.md"), "test\n")?;
        git(&source, ["add", "README.md"], "stage")?;
        git(&source, ["commit", "-m", "Initial commit"], "commit")?;
        let repository = LocalRepository::open(&source, "origin")?;
        let missing = Url::from_file_path(workspace.path().join("missing.git"))
            .map_err(|()| "test path is not absolute")?;

        let Err(error) = repository.publish(&missing, &mut Vec::new()) else {
            return Err("push to a missing repository succeeded".into());
        };
        assert!(!error.to_string().contains("feature;touch"));
        Ok(())
    }
}
