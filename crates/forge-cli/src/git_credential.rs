//! Git credential-helper protocol adapter.

use std::{error::Error, io, io::Read as _, io::Write, process::Command, time::Duration};

use forge_core::{ActorHandle, RepositoryName};
use forge_protocol::v1::{
    IssueGitCredentialRequest, repository_service_client::RepositoryServiceClient,
};
use tonic::{Request, metadata::MetadataValue};
use url::Url;

use crate::{
    MAX_CONTROL_TOKEN_BYTES, auth, control_endpoint_with_timeout, server_url::ForgeServerOrigin,
};

const MAX_HELPER_INPUT_BYTES: u64 = 8 * 1_024;
const HELPER_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) fn setup(server: &str, output: &mut impl Write) -> Result<(), Box<dyn Error>> {
    let origin = ForgeServerOrigin::parse(server)?;
    let executable = match std::env::var_os("FORGE_CLI_LAUNCHER") {
        Some(path) => std::path::PathBuf::from(path),
        None => std::env::current_exe()?,
    };
    if !executable.is_absolute() {
        return Err(io::Error::other("Forge CLI launcher must be an absolute path").into());
    }
    let executable = executable
        .to_str()
        .ok_or_else(|| io::Error::other("Forge executable path is not valid UTF-8"))?;
    let helper = format!("!{} auth git-credential", shell_quote(executable));
    let section = format!("credential.{}", origin.credential_origin());
    run_git_config([
        "--global",
        "--replace-all",
        &format!("{section}.helper"),
        "",
    ])?;
    run_git_config(["--global", "--add", &format!("{section}.helper"), &helper])?;
    run_git_config([
        "--global",
        "--replace-all",
        &format!("{section}.useHttpPath"),
        "true",
    ])?;
    writeln!(
        output,
        "configured Git authentication for {}",
        origin.credential_origin()
    )?;
    Ok(())
}

pub(super) async fn run(operation: &str, output: &mut impl Write) -> Result<(), Box<dyn Error>> {
    if matches!(operation, "store" | "erase") {
        return Ok(());
    }
    if operation != "get" {
        return Err(io::Error::other("unsupported Git credential operation").into());
    }
    let context = read_context(&mut io::stdin().lock())?;
    let (server, owner, name) = context.repository()?;
    let control_token = auth::access_token()?;
    let endpoint = control_endpoint_with_timeout(server.as_str(), &control_token, HELPER_TIMEOUT)?;
    let mut client = RepositoryServiceClient::connect(endpoint).await?;
    let mut request = Request::new(IssueGitCredentialRequest {
        owner: owner.as_str().to_owned(),
        name: name.as_str().to_owned(),
    });
    request.set_timeout(HELPER_TIMEOUT);
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {control_token}"))?,
    );
    let issued = client
        .issue_git_credential(request)
        .await
        .map_err(|error| io::Error::other(format!("Git credential issuance failed: {error}")))?
        .into_inner();
    if issued.token.is_empty()
        || issued.token.len() > MAX_CONTROL_TOKEN_BYTES
        || issued.token.contains(['\r', '\n'])
    {
        return Err(io::Error::other("Forge returned an invalid Git credential").into());
    }
    writeln!(output, "username=forge")?;
    writeln!(output, "password={}", issued.token)?;
    writeln!(output)?;
    Ok(())
}

#[derive(Default)]
struct CredentialContext {
    protocol: Option<String>,
    host: Option<String>,
    path: Option<String>,
}

impl CredentialContext {
    fn repository(self) -> Result<(Url, ActorHandle, RepositoryName), Box<dyn Error>> {
        let protocol = self
            .protocol
            .ok_or_else(|| io::Error::other("Git credential request omitted protocol"))?;
        let host = self
            .host
            .ok_or_else(|| io::Error::other("Git credential request omitted host"))?;
        let path = self
            .path
            .ok_or_else(|| io::Error::other("Git credential request omitted repository path"))?;
        let server = Url::parse(&format!("{protocol}://{host}"))?;
        if !server.username().is_empty()
            || server.password().is_some()
            || server.path() != "/"
            || server.query().is_some()
            || server.fragment().is_some()
        {
            return Err(io::Error::other("Git credential request has an invalid host").into());
        }
        let parts: Vec<_> = path.trim_matches('/').split('/').collect();
        if parts.len() != 2 {
            return Err(
                io::Error::other("Git credential request has an invalid Forge path").into(),
            );
        }
        let repository = parts[1]
            .strip_suffix(".git")
            .ok_or_else(|| io::Error::other("Git credential request has an invalid Forge path"))?;
        Ok((
            server,
            ActorHandle::new(parts[0].to_owned())?,
            RepositoryName::new(repository.to_owned())?,
        ))
    }
}

fn read_context(input: &mut impl io::Read) -> Result<CredentialContext, Box<dyn Error>> {
    let mut bytes = Vec::new();
    input
        .take(MAX_HELPER_INPUT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > usize::try_from(MAX_HELPER_INPUT_BYTES)? {
        return Err(io::Error::other("Git credential request is too large").into());
    }
    let input = String::from_utf8(bytes)?;
    let mut context = CredentialContext::default();
    for line in input.lines().take_while(|line| !line.is_empty()) {
        let Some((key, value)) = line.split_once('=') else {
            return Err(io::Error::other("Git credential request is malformed").into());
        };
        let target = match key {
            "protocol" => &mut context.protocol,
            "host" => &mut context.host,
            "path" => &mut context.path,
            _ => continue,
        };
        if target.replace(value.to_owned()).is_some() {
            return Err(io::Error::other("Git credential request repeats a field").into());
        }
    }
    Ok(context)
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn run_git_config<const N: usize>(arguments: [&str; N]) -> Result<(), Box<dyn Error>> {
    let output = Command::new("git").arg("config").args(arguments).output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "git config failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::CredentialContext;

    #[test]
    fn credential_paths_require_a_canonical_owner_handle() {
        let context = CredentialContext {
            protocol: Some("https".to_owned()),
            host: Some("forge.example.test".to_owned()),
            path: Some("git/Team/project.git".to_owned()),
        };

        assert!(context.repository().is_err());
    }

    #[test]
    fn cli_installs_the_ring_provider_before_tls_clients_are_built() -> Result<(), std::io::Error> {
        crate::install_tls_crypto_provider()?;
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());
        Ok(())
    }
}
