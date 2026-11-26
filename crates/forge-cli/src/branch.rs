use std::{error::Error, io::Write};

use clap::{Arg, ArgAction, Command};
use forge_core::{GitObjectId, GitRefName, MAX_REQUIRED_APPROVALS};
use forge_protocol::v1::{
    Branch, ListBranchesRequest, ListBranchesResponse, SetProtectedRefRequest,
    SetProtectedRefResponse, repository_service_client::RepositoryServiceClient,
};
use tonic::{Request, metadata::MetadataValue};
use uuid::Uuid;

use crate::{
    REQUEST_TIMEOUT, auth, control_endpoint_for_origin, local_repository,
    repository_override_argument, server_origin, server_override_argument,
    terminal::write_safe_text,
};

pub(super) fn command() -> Command {
    Command::new("branch")
        .about("Inspect published branches")
        .subcommand_required(true)
        .subcommand(
            Command::new("list")
                .about("List repository branches")
                .arg(repository_override_argument())
                .arg(
                    Arg::new("limit")
                        .long("limit")
                        .default_value("30")
                        .value_parser(clap::value_parser!(u32).range(1..=100))
                        .help("Maximum number of branches to return"),
                )
                .arg(
                    Arg::new("json")
                        .long("json")
                        .action(ArgAction::SetTrue)
                        .help("Output complete structured JSON"),
                )
                .arg(server_override_argument()),
        )
        .subcommand(protection_command(
            "protect",
            "Protect the published default branch",
            true,
        ))
        .subcommand(protection_command(
            "unprotect",
            "Remove protection from a published branch",
            false,
        ))
}

fn protection_command(name: &'static str, about: &'static str, protect: bool) -> Command {
    let command = Command::new(name)
        .about(about)
        .arg(Arg::new("branch").required(true).value_name("BRANCH"))
        .arg(repository_override_argument())
        .arg(server_override_argument())
        .arg(
            Arg::new("idempotency-key")
                .long("idempotency-key")
                .value_name("UUID")
                .help("Reuse this UUID when retrying an uncertain update"),
        );
    if protect {
        command.arg(
            Arg::new("required-approvals")
                .long("required-approvals")
                .default_value("1")
                .value_parser(clap::value_parser!(u32).range(1..=MAX_REQUIRED_APPROVALS.into()))
                .help("Current approvals required before landing"),
        )
    } else {
        command
    }
}

pub(super) async fn run(
    matches: &clap::ArgMatches,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    match matches.subcommand() {
        Some(("list", list)) => run_list(list, output).await,
        Some(("protect", update)) => run_protection_update(update, true, output).await,
        Some(("unprotect", update)) => run_protection_update(update, false, output).await,
        _ => Err(std::io::Error::other("branch subcommand is required").into()),
    }
}

async fn run_protection_update(
    matches: &clap::ArgMatches,
    protect: bool,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let server = server_origin(matches)?;
    let (owner, repository) = local_repository::repository_identity(matches, &server)?;
    let branch = matches
        .get_one::<String>("branch")
        .ok_or_else(|| std::io::Error::other("branch name is required"))?;
    if branch.starts_with("refs/") {
        return Err(std::io::Error::other("use a short branch name without refs/heads/").into());
    }
    let ref_name = GitRefName::new(format!("refs/heads/{branch}"))?;
    let required_approvals = if protect {
        Some(
            matches
                .get_one::<u32>("required-approvals")
                .copied()
                .ok_or_else(|| std::io::Error::other("required approvals are missing"))?,
        )
    } else {
        None
    };
    let key = matches
        .get_one::<String>("idempotency-key")
        .map_or_else(|| Ok(Uuid::new_v4()), |value| value.parse::<Uuid>())?;
    let token = auth::access_token()?;
    let endpoint = control_endpoint_for_origin(&server, &token, REQUEST_TIMEOUT)?;
    let mut client = RepositoryServiceClient::connect(endpoint).await?;
    let mut request = Request::new(SetProtectedRefRequest {
        idempotency_key: key.to_string(),
        owner: owner.as_str().to_owned(),
        name: repository.as_str().to_owned(),
        ref_name: ref_name.as_str().to_owned(),
        required_approvals,
    });
    request.set_timeout(REQUEST_TIMEOUT);
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    let response = client
        .set_protected_ref(request)
        .await
        .map_err(|error| {
            std::io::Error::other(format!(
                "branch protection update failed; retry with --idempotency-key {key}: {error}"
            ))
        })?
        .into_inner();
    validate_protection_response(&response, ref_name.as_str(), required_approvals)?;
    if let Some(required_approvals) = required_approvals {
        writeln!(
            output,
            "Protected {branch} ({required_approvals} approval{} required)",
            plural_suffix(required_approvals)
        )?;
    } else {
        writeln!(output, "Unprotected {branch}")?;
    }
    Ok(())
}

fn validate_protection_response(
    response: &SetProtectedRefResponse,
    ref_name: &str,
    required_approvals: Option<u32>,
) -> Result<(), Box<dyn Error>> {
    match (&response.policy, required_approvals) {
        (Some(policy), Some(expected))
            if policy.ref_name == ref_name && policy.required_approvals == expected =>
        {
            Ok(())
        }
        (None, None) => Ok(()),
        _ => {
            Err(std::io::Error::other("Forge returned an invalid branch protection result").into())
        }
    }
}

async fn run_list(
    matches: &clap::ArgMatches,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let server = server_origin(matches)?;
    let (owner, repository) = local_repository::repository_identity(matches, &server)?;
    let page_size = matches
        .get_one::<u32>("limit")
        .copied()
        .ok_or_else(|| std::io::Error::other("branch list requires a limit"))?;
    let token = auth::access_token()?;
    let endpoint = control_endpoint_for_origin(&server, &token, REQUEST_TIMEOUT)?;
    let mut client = RepositoryServiceClient::connect(endpoint).await?;
    let mut request = Request::new(ListBranchesRequest {
        owner: owner.as_str().to_owned(),
        name: repository.as_str().to_owned(),
        page_size,
        page_token: String::new(),
    });
    request.set_timeout(REQUEST_TIMEOUT);
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    let response = client.list_branches(request).await?.into_inner();
    validate_response(&response)?;
    if matches.get_flag("json") {
        write_json(output, &response)?;
    } else {
        write_markdown(output, &response.branches)?;
    }
    Ok(())
}

fn validate_response(response: &ListBranchesResponse) -> Result<(), Box<dyn Error>> {
    let mut previous = None;
    let mut default_count = 0_u8;
    for branch in &response.branches {
        let ref_name = GitRefName::new(branch.ref_name.clone())?;
        if !ref_name.as_str().starts_with("refs/heads/")
            || branch.head_commit_id.parse::<GitObjectId>().is_err()
            || branch.generation <= 0
        {
            return Err(std::io::Error::other("Forge returned invalid branch metadata").into());
        }
        if previous.is_some_and(|previous| previous >= ref_name.as_str()) {
            return Err(std::io::Error::other("Forge returned unordered branches").into());
        }
        previous = Some(branch.ref_name.as_str());
        if branch.is_default {
            default_count = default_count.saturating_add(1);
        }
        if branch.required_approvals.is_some_and(|approvals| {
            approvals == 0 || approvals > u32::from(MAX_REQUIRED_APPROVALS)
        }) {
            return Err(std::io::Error::other("Forge returned invalid branch protection").into());
        }
    }
    if default_count > 1 {
        return Err(std::io::Error::other("Forge returned multiple default branches").into());
    }
    Ok(())
}

fn write_markdown(output: &mut impl Write, branches: &[Branch]) -> Result<(), Box<dyn Error>> {
    for branch in branches {
        write!(output, "- ")?;
        write_safe_text(output, short_branch(&branch.ref_name))?;
        match (branch.is_default, branch.required_approvals) {
            (true, Some(approvals)) => write!(
                output,
                " (default, protected: {approvals} approval{})",
                plural_suffix(approvals)
            )?,
            (true, None) => write!(output, " (default)")?,
            (false, Some(approvals)) => write!(
                output,
                " (protected: {approvals} approval{})",
                plural_suffix(approvals)
            )?,
            (false, None) => {}
        }
        writeln!(output, " — `{}`", short_id(&branch.head_commit_id)?)?;
    }
    Ok(())
}

fn write_json(
    output: &mut impl Write,
    response: &ListBranchesResponse,
) -> Result<(), Box<dyn Error>> {
    let branches = response
        .branches
        .iter()
        .map(|branch| {
            serde_json::json!({
                "ref_name": branch.ref_name,
                "head_commit_id": branch.head_commit_id,
                "generation": branch.generation,
                "is_default": branch.is_default,
                "required_approvals": branch.required_approvals,
            })
        })
        .collect::<Vec<_>>();
    serde_json::to_writer(
        &mut *output,
        &serde_json::json!({
            "branches": branches,
            "next_page_token": response.next_page_token,
        }),
    )?;
    writeln!(output)?;
    Ok(())
}

fn short_branch(ref_name: &str) -> &str {
    ref_name.strip_prefix("refs/heads/").unwrap_or(ref_name)
}

const fn plural_suffix(count: u32) -> &'static str {
    if count == 1 { "" } else { "s" }
}

fn short_id(commit_id: &str) -> Result<&str, std::io::Error> {
    commit_id
        .get(..7)
        .ok_or_else(|| std::io::Error::other("Forge returned an invalid branch commit ID"))
}
