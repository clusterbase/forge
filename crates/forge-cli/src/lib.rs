//! Command-line workflows for Forge.

use std::{error::Error, ffi::OsString, io::Write, time::Duration};

#[cfg(test)]
use axum as _;
use base64 as _;
use clap::{Arg, Command};
use forge_core::{ActorHandle, RepositoryName};
use forge_protocol::v1::{
    CheckRepositoryRequest, CheckRepositoryResponse, CreateRepositoryRequest,
    GetPublicationReceiptRequest, GetPublicationReceiptResponse,
    repository_service_client::RepositoryServiceClient,
};
use getrandom as _;
use home as _;
#[cfg(test)]
use http_body_util as _;
#[cfg(test)]
use hyper as _;
#[cfg(test)]
use hyper_util as _;
use sha2 as _;
use tonic::{Request, metadata::MetadataValue, transport::Endpoint};
use url::Url;
use uuid::Uuid;
use webbrowser as _;

mod audit;
mod auth;
mod auth_handle;
mod branch;
mod change;
mod change_merge;
mod change_review;
mod change_slice;
mod change_stack;
mod change_state;
mod commit;
mod config;
mod git_credential;
mod health;
mod issue;
mod local_repository;
mod repository_import;
mod server_url;
mod terminal;
mod tls;

use server_url::ForgeServerOrigin;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const INTEGRITY_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_CONTROL_TOKEN_BYTES: usize = 8 * 1_024;
const MAX_SOURCE_RESPONSE_BYTES: usize = 9 * 1_024 * 1_024;
const ROOT_HELP: &str = r"Forge
Git hosting and collaboration for humans and AI agents.

Usage: forge <COMMAND>

Getting started:
  auth         Authenticate with Forge
  health       Check whether a Forge server is reachable and healthy
  repo         Manage Forge repositories

Collaboration:
  issue        Work with repository issues
  change       Work with repository changes

Repository inspection:
  branch       Inspect published branches
  commit       Inspect published commits

Operations:
  audit        Inspect repository mutation history
  publication  Inspect accepted publications

Options:
  -h, --help     Print help
  -V, --version  Print version

Examples:
  forge auth login
  forge repo create <name>
  forge issue list
  forge change list

Run 'forge <command> --help' for details.
";

/// Parses and executes a Forge command, writing successful output to `output`.
///
/// # Errors
///
/// Returns an error for invalid arguments, invalid server responses, transport
/// failures, timeouts, or output failures.
pub async fn run(
    args: impl IntoIterator<Item = OsString>,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let args = args.into_iter().collect::<Vec<_>>();
    if root_help_requested(&args) {
        write!(output, "{ROOT_HELP}")?;
        return Ok(());
    }
    install_tls_crypto_provider()?;
    let matches = match command().try_get_matches_from(args) {
        Ok(matches) => matches,
        Err(error)
            if matches!(
                error.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) =>
        {
            write!(output, "{error}")?;
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };

    if let Some(("health", health)) = matches.subcommand() {
        let server = server_origin(health)?;
        return health::check(server.as_str(), output).await;
    }
    if let Some(("auth", auth)) = matches.subcommand() {
        return run_auth(auth, output).await;
    }
    if let Some(("audit", audit)) = matches.subcommand() {
        return audit::run(audit, output).await;
    }
    if let Some(("repo", repo)) = matches.subcommand()
        && let Some(("create", create)) = repo.subcommand()
    {
        return run_repository_create(create, output).await;
    }
    if let Some(("repo", repo)) = matches.subcommand()
        && let Some(("check", check)) = repo.subcommand()
    {
        return run_repository_check(check, output).await;
    }
    if let Some(("repo", repo)) = matches.subcommand()
        && let Some(("import", import)) = repo.subcommand()
    {
        return repository_import::run(import, output).await;
    }
    if let Some(("issue", issue)) = matches.subcommand() {
        return issue::run(issue, output).await;
    }
    if let Some(("branch", branch)) = matches.subcommand() {
        return branch::run(branch, output).await;
    }
    if let Some(("change", change)) = matches.subcommand() {
        return change::run(change, output).await;
    }
    if let Some(("commit", commit)) = matches.subcommand() {
        return commit::run(commit, output).await;
    }
    if let Some(("publication", publication)) = matches.subcommand()
        && let Some(("show", show)) = publication.subcommand()
    {
        let server = server_origin(show)?;
        let repository_id = required_argument(
            show,
            "repository",
            "publication show requires a repository ID",
        )?;
        let receipt_id =
            required_argument(show, "receipt-id", "publication show requires a receipt ID")?;
        let token = auth::access_token()?;
        return show_publication(server.as_str(), &token, repository_id, receipt_id, output).await;
    }

    Err(std::io::Error::other("unknown Forge command").into())
}

fn root_help_requested(args: &[OsString]) -> bool {
    args.len() <= 1
        || (args.len() == 2 && matches!(args[1].to_str(), Some("-h" | "--help" | "help")))
}

fn install_tls_crypto_provider() -> Result<(), std::io::Error> {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _install_result = rustls::crypto::ring::default_provider().install_default();
    }
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        return Err(std::io::Error::other(
            "could not install the Forge TLS crypto provider",
        ));
    }
    Ok(())
}

async fn run_repository_create(
    create: &clap::ArgMatches,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let server = server_origin(create)?;
    let name = required_argument(create, "name", "repo create requires a repository name")?;
    let name = RepositoryName::new(name.to_owned())?;
    let source = create
        .get_one::<std::path::PathBuf>("source")
        .ok_or_else(|| std::io::Error::other("repo create requires a source repository"))?;
    let remote = required_argument(create, "remote", "repo create requires a remote name")?;
    let source = local_repository::LocalRepository::open(source, remote)?;
    let default_branch = source.branch();
    if let Some(remote) = source.publication_retry(&server, &name)? {
        writeln!(output, "remote: {remote}")?;
        source.publish(&remote, output)?;
        return Ok(());
    }
    let idempotency_key = create
        .get_one::<String>("idempotency-key")
        .map_or_else(|| Ok(Uuid::new_v4()), |value| value.parse::<Uuid>())?;
    let token = auth::access_token()?;
    let created = create_repository(
        &server,
        &token,
        &name,
        default_branch,
        idempotency_key,
        output,
    )
    .await?;
    source.publish(&created.remote, output)?;
    Ok(())
}

async fn run_auth(
    matches: &clap::ArgMatches,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    match matches.subcommand() {
        Some(("status", _)) => auth::write_status(output).map_err(Into::into),
        Some(("logout", _)) => {
            auth::logout()?;
            writeln!(output, "logged out")?;
            Ok(())
        }
        Some(("login", login)) => {
            auth::login(
                login.get_flag("device"),
                login.get_flag("browser"),
                login.get_flag("replace-session"),
            )
            .await?;
            writeln!(output, "logged in")?;
            Ok(())
        }
        Some(("git-credential", helper)) => {
            let operation = required_argument(
                helper,
                "operation",
                "Git credential helper requires an operation",
            )?;
            git_credential::run(operation, output).await
        }
        Some(("setup-git", setup)) => {
            let server = server_origin(setup)?;
            git_credential::setup(server.as_str(), output)
        }
        Some(("handle", handle)) => auth_handle::run(handle, output).await,
        _ => Err(std::io::Error::other("unknown Forge auth command").into()),
    }
}

async fn run_repository_check(
    check: &clap::ArgMatches,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let server = server_origin(check)?;
    let repository_id =
        required_argument(check, "repository", "repo check requires a repository ID")?;
    let token = auth::access_token()?;
    check_repository(
        server.as_str(),
        &token,
        repository_id,
        check.get_flag("repair"),
        output,
    )
    .await
}

fn command() -> Command {
    Command::new("forge")
        .version(env!("CARGO_PKG_VERSION"))
        .about("Work with Forge")
        .subcommand_required(true)
        .subcommand(auth_command())
        .subcommand(
            Command::new("health")
                .about("Check whether a Forge server is reachable and healthy")
                .arg(Arg::new("server").help("Forge server URL override")),
        )
        .subcommand(
            Command::new("repo")
                .about("Manage Forge repositories")
                .subcommand_required(true)
                .subcommand(repository_create_command())
                .subcommand(repository_import::command())
                .subcommand(repository_check_command()),
        )
        .subcommand(issue::command())
        .subcommand(audit::command())
        .subcommand(branch::command())
        .subcommand(change::command())
        .subcommand(commit::command())
        .subcommand(publication_command())
}

fn repository_create_command() -> Command {
    Command::new("create")
        .about("Create a repository")
        .arg(
            Arg::new("remote")
                .long("remote")
                .value_name("NAME")
                .default_value("origin")
                .help("Git remote to add; use forge to preserve an existing GitHub origin"),
        )
        .arg(
            Arg::new("name")
                .required(true)
                .value_name("NAME")
                .help("Repository name within your Forge namespace"),
        )
        .arg(server_override_argument())
        .arg(
            Arg::new("source")
                .long("source")
                .value_name("PATH")
                .default_value(".")
                .value_parser(clap::value_parser!(std::path::PathBuf))
                .help("Local repository to publish; defaults to the current directory"),
        )
        .arg(
            Arg::new("idempotency-key")
                .long("idempotency-key")
                .value_name("UUID")
                .help("Reuse this UUID when retrying an uncertain creation"),
        )
}

fn auth_command() -> Command {
    Command::new("auth")
        .about("Authenticate with Forge")
        .subcommand_required(true)
        .subcommand(
            Command::new("login")
                .about("Log in to Forge")
                .arg(
                    Arg::new("device")
                        .long("device")
                        .conflicts_with("browser")
                        .action(clap::ArgAction::SetTrue)
                        .help("Use device authorization"),
                )
                .arg(
                    Arg::new("browser")
                        .long("browser")
                        .conflicts_with("device")
                        .action(clap::ArgAction::SetTrue)
                        .help("Use a local browser callback"),
                )
                .arg(
                    Arg::new("replace-session")
                        .long("replace-session")
                        .action(clap::ArgAction::SetTrue)
                        .help("Intentionally replace an existing Forge session"),
                ),
        )
        .subcommand(Command::new("status").about("Show the saved login status"))
        .subcommand(Command::new("logout").about("Remove the saved Forge session"))
        .subcommand(auth_handle::command())
        .subcommand(
            Command::new("setup-git")
                .about("Configure Git to use Forge authentication")
                .arg(server_override_argument()),
        )
        .subcommand(
            Command::new("git-credential")
                .hide(true)
                .arg(Arg::new("operation").required(true).hide(true)),
        )
}

fn repository_check_command() -> Command {
    Command::new("check")
        .about("Verify a repository's authoritative published graph")
        .arg(server_override_argument())
        .arg(
            Arg::new("repository")
                .long("repository")
                .required(true)
                .value_name("UUID")
                .help("Forge repository ID"),
        )
        .arg(
            Arg::new("repair")
                .long("repair")
                .action(clap::ArgAction::SetTrue)
                .help("Attempt to refresh reachable disposable caches from authority"),
        )
}

async fn check_repository(
    server: &str,
    token: &str,
    repository_id: &str,
    repair_cache: bool,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let endpoint = control_endpoint_with_timeout(server, token, INTEGRITY_TIMEOUT)?;
    let mut client = RepositoryServiceClient::connect(endpoint).await?;
    let mut request = Request::new(CheckRepositoryRequest {
        repository_id: repository_id.to_owned(),
        repair_cache,
    });
    request.set_timeout(INTEGRITY_TIMEOUT);
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    let report = client
        .check_repository(request)
        .await
        .map_err(|error| std::io::Error::other(format!("repository check failed: {error}")))?
        .into_inner();
    write_repository_check(output, &report)?;
    Ok(())
}

fn write_repository_check(
    output: &mut impl Write,
    report: &CheckRepositoryResponse,
) -> Result<(), std::io::Error> {
    writeln!(output, "repository {}", report.repository_id)?;
    writeln!(output, "status healthy")?;
    writeln!(output, "refs {}", report.ref_count)?;
    writeln!(output, "objects {}", report.object_count)?;
    writeln!(output, "bytes {}", report.object_bytes)?;
    if report.cache_refresh_attempted {
        writeln!(output, "cache refresh attempted")?;
    }
    Ok(())
}

fn publication_command() -> Command {
    Command::new("publication")
        .about("Inspect accepted publications")
        .subcommand_required(true)
        .subcommand(
            Command::new("show")
                .about("Show one authenticated publication receipt")
                .arg(server_override_argument())
                .arg(
                    Arg::new("repository")
                        .long("repository")
                        .required(true)
                        .value_name("UUID")
                        .help("Forge repository ID"),
                )
                .arg(
                    Arg::new("receipt-id")
                        .required(true)
                        .value_name("UUID")
                        .help("Publication receipt ID returned by Forge"),
                ),
        )
}

async fn show_publication(
    server: &str,
    token: &str,
    repository_id: &str,
    receipt_id: &str,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let endpoint = control_endpoint(server, token)?;
    let mut client = RepositoryServiceClient::connect(endpoint).await?;
    let mut request = Request::new(GetPublicationReceiptRequest {
        repository_id: repository_id.to_owned(),
        receipt_id: receipt_id.to_owned(),
    });
    request.set_timeout(REQUEST_TIMEOUT);
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    let receipt = client
        .get_publication_receipt(request)
        .await
        .map_err(|error| std::io::Error::other(format!("publication lookup failed: {error}")))?
        .into_inner();
    write_publication(output, &receipt)?;
    Ok(())
}

fn write_publication(
    output: &mut impl Write,
    receipt: &GetPublicationReceiptResponse,
) -> Result<(), std::io::Error> {
    writeln!(output, "receipt {}", receipt.receipt_id)?;
    writeln!(output, "repository {}", receipt.repository_id)?;
    writeln!(output, "generation {}", receipt.generation)?;
    writeln!(output, "actor {}", receipt.actor_id)?;
    writeln!(output, "published-at {}", receipt.published_at_unix_seconds)?;
    for result in &receipt.refs {
        let previous = result.previous_object_id.as_deref().unwrap_or("create");
        let new = result.new_object_id.as_deref().unwrap_or("delete");
        writeln!(output, "ref {} {} {}", result.ref_name, previous, new)?;
    }
    Ok(())
}

fn required_argument<'a>(
    matches: &'a clap::ArgMatches,
    name: &str,
    message: &str,
) -> Result<&'a str, std::io::Error> {
    matches
        .get_one::<String>(name)
        .map(String::as_str)
        .ok_or_else(|| std::io::Error::other(message))
}

fn repository_override_argument() -> Arg {
    Arg::new("repo")
        .long("repo")
        .value_name("OWNER/REPOSITORY")
        .help("Repository override; defaults to the current checkout's origin")
}

fn server_override_argument() -> Arg {
    Arg::new("server")
        .long("server")
        .help("Forge server URL override")
}

fn server_origin(matches: &clap::ArgMatches) -> Result<ForgeServerOrigin, Box<dyn Error>> {
    if let Some(server) = matches.get_one::<String>("server") {
        return ForgeServerOrigin::parse(server);
    }
    let server = config::server()?.ok_or_else(|| {
        std::io::Error::other(
            "Forge server is not configured; set `server` in ~/.forge/config.toml or pass --server",
        )
    })?;
    ForgeServerOrigin::parse(&server)
}

struct CreatedRepository {
    id: Uuid,
    remote: Url,
    owner: ActorHandle,
}

async fn create_repository(
    server: &ForgeServerOrigin,
    token: &str,
    name: &RepositoryName,
    default_branch: &str,
    idempotency_key: Uuid,
    output: &mut impl Write,
) -> Result<CreatedRepository, Box<dyn Error>> {
    let endpoint = control_endpoint_for_origin(server, token, REQUEST_TIMEOUT)?;
    let mut client = RepositoryServiceClient::connect(endpoint).await?;
    let default_ref_name = format!("refs/heads/{default_branch}");
    let mut request = Request::new(CreateRepositoryRequest {
        idempotency_key: idempotency_key.to_string(),
        default_ref_name,
        name: name.as_str().to_owned(),
    });
    request.set_timeout(REQUEST_TIMEOUT);
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    let created = client
        .create_repository(request)
        .await
        .map_err(|error| {
            if error.code() == tonic::Code::FailedPrecondition
                && error.message() == forge_protocol::HANDLE_REQUIRED
            {
                return std::io::Error::other(format!(
                    "Open {} with your Cluster account and claim a Forge handle. Then retry with --idempotency-key {idempotency_key}.",
                    server.as_url()
                ));
            }
            std::io::Error::other(format!(
                "repository creation failed; retry with --idempotency-key {idempotency_key}: {error}"
            ))
        })?
        .into_inner();
    let repository_id = created.repository_id.parse::<Uuid>()?;
    let created_name = RepositoryName::new(created.name)?;
    let created_owner = ActorHandle::new(created.owner)?;
    if created_name != *name {
        return Err(
            std::io::Error::other("Forge returned a mismatched repository identity").into(),
        );
    }
    let mut remote = server.as_url().clone();
    remote
        .path_segments_mut()
        .map_err(|()| std::io::Error::other("Forge server URL cannot contain Git paths"))?
        .pop_if_empty()
        .push(created_owner.as_str())
        .push(&format!("{}.git", created_name.as_str()));
    writeln!(output, "repository: {repository_id}")?;
    writeln!(output, "remote: {remote}")?;
    Ok(CreatedRepository {
        id: repository_id,
        remote,
        owner: created_owner,
    })
}

fn control_endpoint(server: &str, token: &str) -> Result<Endpoint, Box<dyn Error>> {
    control_endpoint_with_timeout(server, token, REQUEST_TIMEOUT)
}

fn control_endpoint_with_timeout(
    server: &str,
    token: &str,
    timeout: Duration,
) -> Result<Endpoint, Box<dyn Error>> {
    let server = ForgeServerOrigin::parse(server)?;
    control_endpoint_for_origin(&server, token, timeout)
}

fn control_endpoint_for_origin(
    server: &ForgeServerOrigin,
    token: &str,
    timeout: Duration,
) -> Result<Endpoint, Box<dyn Error>> {
    if token.is_empty() || token.len() > MAX_CONTROL_TOKEN_BYTES || token.contains(' ') {
        return Err(std::io::Error::other("FORGE_TOKEN is malformed").into());
    }
    let mut endpoint = Endpoint::from_shared(server.as_str().to_owned())?
        .connect_timeout(REQUEST_TIMEOUT)
        .timeout(timeout);
    if server.uses_https()
        && let Some(config) = tls::control_config()?
    {
        endpoint = endpoint.tls_config(config)?;
    }
    Ok(endpoint)
}

#[cfg(test)]
mod tests {
    use forge_protocol::v1::{GetPublicationReceiptResponse, PublicationRefResult};

    use super::{ROOT_HELP, command, write_publication};

    #[test]
    fn publication_output_names_ref_deletion() -> Result<(), std::io::Error> {
        let receipt = GetPublicationReceiptResponse {
            refs: vec![PublicationRefResult {
                ref_name: "refs/heads/topic".to_owned(),
                previous_object_id: Some("1111111111111111111111111111111111111111".to_owned()),
                new_object_id: None,
            }],
            ..GetPublicationReceiptResponse::default()
        };
        let mut output = Vec::new();

        write_publication(&mut output, &receipt)?;

        assert!(
            String::from_utf8_lossy(&output)
                .contains("ref refs/heads/topic 1111111111111111111111111111111111111111 delete\n")
        );
        Ok(())
    }

    #[test]
    fn root_help_matches_visible_commands() -> Result<(), &'static str> {
        let command = command();
        let visible_commands = command
            .get_subcommands()
            .filter(|subcommand| !subcommand.is_hide_set())
            .collect::<Vec<_>>();
        let menu_lines = ROOT_HELP
            .split_once("\nOptions:\n")
            .ok_or("root help must contain its options section")?
            .0
            .lines()
            .filter(|line| line.starts_with("  "))
            .collect::<Vec<_>>();

        assert_eq!(menu_lines.len(), visible_commands.len());
        for subcommand in visible_commands {
            let description = subcommand
                .get_about()
                .ok_or("every visible root command must have a description")?;
            let expected = format!("  {:<12} {description}", subcommand.get_name());
            assert_eq!(
                menu_lines.iter().filter(|line| **line == expected).count(),
                1,
                "root help must list each visible command exactly once"
            );
        }
        Ok(())
    }
}
