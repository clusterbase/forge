use std::{error::Error, io::Write, path::Path};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::{DateTime, SecondsFormat};
use clap::{Arg, Command};
use forge_core::GitRefName;
use forge_protocol::v1::{
    CommitSummary, GetCommitRequest, GetCommitResponse, GitSignature, ListCommitsRequest,
    ListCommitsResponse, source_service_client::SourceServiceClient,
};
use tonic::{Request, metadata::MetadataValue};

use crate::{
    MAX_SOURCE_RESPONSE_BYTES, REQUEST_TIMEOUT, auth, control_endpoint_for_origin,
    local_repository, repository_override_argument, required_argument, server_origin,
    server_override_argument, terminal::is_bidirectional_control,
};

pub(super) fn command() -> Command {
    Command::new("commit")
        .about("Inspect published commits")
        .subcommand_required(true)
        .subcommand(list_command())
        .subcommand(
            Command::new("show")
                .about("Show one exact ref-pinned commit")
                .arg(server_override_argument())
                .arg(
                    Arg::new("repository")
                        .long("repository")
                        .required(true)
                        .value_name("UUID")
                        .help("Forge repository ID"),
                )
                .arg(
                    Arg::new("ref")
                        .long("ref")
                        .required(true)
                        .value_name("REF")
                        .help("Fully qualified published ref"),
                )
                .arg(
                    Arg::new("commit-id")
                        .required(true)
                        .value_name("COMMIT")
                        .help("Complete Git commit ID"),
                ),
        )
}

fn list_command() -> Command {
    Command::new("list")
        .about("List a branch's first-parent commit history")
        .arg(
            Arg::new("branch")
                .long("branch")
                .value_name("BRANCH")
                .help("Branch to list; defaults to the current or repository default branch"),
        )
        .arg(repository_override_argument())
        .arg(
            Arg::new("limit")
                .long("limit")
                .default_value("30")
                .value_parser(clap::value_parser!(u32).range(1..=100))
                .help("Maximum number of newest commits to return"),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(clap::ArgAction::SetTrue)
                .help("Output complete structured JSON"),
        )
        .arg(server_override_argument())
}

pub(super) async fn run(
    matches: &clap::ArgMatches,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    match matches.subcommand() {
        Some(("list", list)) => run_list(list, output).await,
        Some(("show", show)) => run_show(show, output).await,
        _ => Err(std::io::Error::other("commit subcommand is required").into()),
    }
}

async fn run_list(
    matches: &clap::ArgMatches,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let server = server_origin(matches)?;
    let (owner, repository) = local_repository::repository_identity(matches, &server)?;
    let ref_name = branch_ref(matches)?;
    let page_size = matches
        .get_one::<u32>("limit")
        .copied()
        .ok_or_else(|| std::io::Error::other("commit list requires a limit"))?;
    let token = auth::access_token()?;
    let endpoint = control_endpoint_for_origin(&server, &token, REQUEST_TIMEOUT)?;
    let mut client = SourceServiceClient::connect(endpoint)
        .await?
        .max_decoding_message_size(MAX_SOURCE_RESPONSE_BYTES);
    let mut request = Request::new(ListCommitsRequest {
        owner: owner.as_str().to_owned(),
        repository: repository.as_str().to_owned(),
        ref_name,
        page_size,
        page_token: String::new(),
    });
    request.set_timeout(REQUEST_TIMEOUT);
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    let response = client.list_commits(request).await?.into_inner();
    if matches.get_flag("json") {
        write_json(output, &response)?;
    } else {
        write_markdown(output, &response)?;
    }
    Ok(())
}

async fn run_show(
    matches: &clap::ArgMatches,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let server = server_origin(matches)?;
    let repository_id = required_argument(
        matches,
        "repository",
        "commit show requires a repository ID",
    )?;
    let ref_name = required_argument(matches, "ref", "commit show requires a ref")?;
    let commit_id = required_argument(matches, "commit-id", "commit show requires a commit ID")?;
    let token = auth::access_token()?;
    let endpoint = control_endpoint_for_origin(&server, &token, REQUEST_TIMEOUT)?;
    let mut client = SourceServiceClient::connect(endpoint)
        .await?
        .max_decoding_message_size(MAX_SOURCE_RESPONSE_BYTES);
    let mut request = Request::new(GetCommitRequest {
        repository_id: repository_id.to_owned(),
        ref_name: ref_name.to_owned(),
        commit_id: commit_id.to_owned(),
    });
    request.set_timeout(REQUEST_TIMEOUT);
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    let commit = client
        .get_commit(request)
        .await
        .map_err(|error| std::io::Error::other(format!("commit lookup failed: {error}")))?
        .into_inner();
    write_commit(output, &commit)
}

fn write_commit(output: &mut impl Write, commit: &GetCommitResponse) -> Result<(), Box<dyn Error>> {
    let author = required_signature(commit.author.as_ref(), "author")?;
    let author_timezone = timezone(author.timezone_offset_seconds)?;
    let committer = required_signature(commit.committer.as_ref(), "committer")?;
    let committer_timezone = timezone(committer.timezone_offset_seconds)?;

    writeln!(output, "commit {}", commit.commit_id)?;
    writeln!(output, "ref {}", commit.ref_name)?;
    writeln!(output, "generation {}", commit.generation)?;
    writeln!(output, "tree {}", commit.tree_id)?;
    for parent_id in &commit.parent_ids {
        writeln!(output, "parent {parent_id}")?;
    }
    write_signature(output, "author", author, &author_timezone)?;
    write_signature(output, "committer", committer, &committer_timezone)?;
    if let Some(encoding) = &commit.encoding {
        output.write_all(b"encoding ")?;
        output.write_all(encoding)?;
        output.write_all(b"\n")?;
    }
    output.write_all(b"\n")?;
    output.write_all(&commit.message)?;
    Ok(())
}

fn required_signature<'a>(
    signature: Option<&'a GitSignature>,
    field: &str,
) -> Result<&'a GitSignature, std::io::Error> {
    signature.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Forge returned a commit without its {field}"),
        )
    })
}

fn write_signature(
    output: &mut impl Write,
    field: &str,
    signature: &GitSignature,
    timezone: &str,
) -> Result<(), std::io::Error> {
    write!(output, "{field} ")?;
    output.write_all(&signature.name)?;
    output.write_all(b" <")?;
    output.write_all(&signature.email)?;
    writeln!(output, "> {} {}", signature.timestamp_seconds, timezone)?;
    Ok(())
}

fn timezone(offset_seconds: i32) -> Result<String, std::io::Error> {
    if offset_seconds % 60 != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Forge returned a timezone with sub-minute precision",
        ));
    }
    let sign = if offset_seconds < 0 { '-' } else { '+' };
    let total_minutes = i64::from(offset_seconds).abs() / 60;
    Ok(format!(
        "{sign}{:02}{:02}",
        total_minutes / 60,
        total_minutes % 60
    ))
}

fn branch_ref(matches: &clap::ArgMatches) -> Result<String, Box<dyn Error>> {
    let branch = if let Some(branch) = matches.get_one::<String>("branch") {
        Some(branch.clone())
    } else if matches.get_one::<String>("repo").is_none() {
        local_repository::current_branch(Path::new("."))?
    } else {
        None
    };
    branch
        .map(|branch| GitRefName::new(format!("refs/heads/{branch}")))
        .transpose()
        .map(|ref_name| ref_name.map_or_else(String::new, |name| name.as_str().to_owned()))
        .map_err(Into::into)
}

fn write_markdown(
    output: &mut impl Write,
    response: &ListCommitsResponse,
) -> Result<(), Box<dyn Error>> {
    writeln!(
        output,
        "# {}",
        response.ref_name.trim_start_matches("refs/heads/")
    )?;
    writeln!(output)?;
    for commit in &response.commits {
        let author = commit
            .author
            .as_ref()
            .ok_or_else(|| std::io::Error::other("Forge returned a commit without its author"))?;
        let timestamp = DateTime::from_timestamp(author.timestamp_seconds, 0)
            .ok_or_else(|| std::io::Error::other("Forge returned an invalid commit timestamp"))?
            .to_rfc3339_opts(SecondsFormat::Secs, true);
        write!(output, "- `{}` ", short_id(&commit.commit_id)?)?;
        write_terminal_safe(output, subject(&commit.message))?;
        write!(output, " — ")?;
        write_terminal_safe(output, &author.name)?;
        writeln!(output, " — {timestamp}")?;
    }
    Ok(())
}

fn write_json(
    output: &mut impl Write,
    response: &ListCommitsResponse,
) -> Result<(), Box<dyn Error>> {
    let commits = response
        .commits
        .iter()
        .map(commit_json)
        .collect::<Result<Vec<_>, std::io::Error>>()?;
    serde_json::to_writer(
        &mut *output,
        &serde_json::json!({
            "ref_name": response.ref_name,
            "head_commit_id": response.head_commit_id,
            "generation": response.generation,
            "commits": commits,
            "next_page_token": response.next_page_token,
        }),
    )?;
    writeln!(output)?;
    Ok(())
}

fn commit_json(commit: &CommitSummary) -> Result<serde_json::Value, std::io::Error> {
    let author = commit
        .author
        .as_ref()
        .ok_or_else(|| std::io::Error::other("Forge returned a commit without its author"))?;
    let committer = commit
        .committer
        .as_ref()
        .ok_or_else(|| std::io::Error::other("Forge returned a commit without its committer"))?;
    Ok(serde_json::json!({
        "commit_id": commit.commit_id,
        "parent_ids": commit.parent_ids,
        "author": signature_json(author),
        "committer": signature_json(committer),
        "message_base64": STANDARD.encode(&commit.message),
    }))
}

fn signature_json(signature: &forge_protocol::v1::GitSignature) -> serde_json::Value {
    serde_json::json!({
        "name_base64": STANDARD.encode(&signature.name),
        "email_base64": STANDARD.encode(&signature.email),
        "timestamp_seconds": signature.timestamp_seconds,
        "timezone_offset_seconds": signature.timezone_offset_seconds,
    })
}

fn subject(message: &[u8]) -> &[u8] {
    message
        .split(|byte| *byte == b'\n')
        .next()
        .unwrap_or_default()
}

fn short_id(commit_id: &str) -> Result<&str, std::io::Error> {
    commit_id
        .get(..7)
        .ok_or_else(|| std::io::Error::other("Forge returned an invalid commit ID"))
}

fn write_terminal_safe(output: &mut impl Write, value: &[u8]) -> std::io::Result<()> {
    if let Ok(value) = std::str::from_utf8(value) {
        for character in value.chars() {
            if character.is_control() || is_bidirectional_control(character) {
                write!(output, "\\u{{{:x}}}", u32::from(character))?;
            } else {
                write!(output, "{character}")?;
            }
        }
    } else {
        for &byte in value {
            if byte.is_ascii_graphic() || byte == b' ' {
                output.write_all(&[byte])?;
            } else {
                write!(output, "\\x{byte:02x}")?;
            }
        }
    }
    Ok(())
}
