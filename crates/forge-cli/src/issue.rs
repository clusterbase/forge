use std::{error::Error, io::Write};

use chrono::{DateTime, SecondsFormat};
use clap::{Arg, Command};
use forge_core::{CollaborationContent, IssueCommentBody};
use forge_protocol::v1::{
    CreateIssueCommentRequest, CreateIssueRequest, GetIssueRequest, Issue, IssueComment,
    IssueState, IssueStateFilter, ListIssueCommentsRequest, ListIssueCommentsResponse,
    ListIssuesRequest, SetIssueStateRequest, issue_service_client::IssueServiceClient,
};
use tonic::{Request, metadata::MetadataValue};
use uuid::Uuid;

use crate::{
    REQUEST_TIMEOUT, auth, control_endpoint_for_origin, local_repository,
    repository_override_argument, server_origin, server_override_argument,
    terminal::write_safe_text,
};

pub(super) fn command() -> Command {
    Command::new("issue")
        .about("Work with repository issues")
        .subcommand_required(true)
        .subcommand(
            Command::new("create")
                .about("Create an issue")
                .arg(
                    Arg::new("title")
                        .long("title")
                        .required(true)
                        .value_name("TITLE"),
                )
                .arg(
                    Arg::new("body")
                        .long("body")
                        .default_value("")
                        .value_name("BODY"),
                )
                .arg(repository_override_argument())
                .arg(server_override_argument())
                .arg(
                    Arg::new("idempotency-key")
                        .long("idempotency-key")
                        .value_name("UUID")
                        .help("Reuse this UUID when retrying an uncertain creation"),
                ),
        )
        .subcommand(
            Command::new("list")
                .about("List issues")
                .arg(repository_override_argument())
                .arg(server_override_argument())
                .arg(
                    Arg::new("limit")
                        .long("limit")
                        .default_value("30")
                        .value_parser(clap::value_parser!(u32).range(1..=100))
                        .help("Maximum number of newest issues to return"),
                )
                .arg(
                    Arg::new("state")
                        .long("state")
                        .default_value("open")
                        .value_parser(["open", "closed", "all"])
                        .help("Lifecycle states to include"),
                ),
        )
        .subcommand(comment_command())
        .subcommand(view_command())
        .subcommand(state_command("close", "Close an issue"))
        .subcommand(state_command("reopen", "Reopen an issue"))
}

fn state_command(name: &'static str, about: &'static str) -> Command {
    Command::new(name)
        .about(about)
        .arg(
            Arg::new("number")
                .required(true)
                .value_name("NUMBER")
                .value_parser(clap::value_parser!(u64).range(1..)),
        )
        .arg(repository_override_argument())
        .arg(server_override_argument())
        .arg(
            Arg::new("idempotency-key")
                .long("idempotency-key")
                .value_name("UUID")
                .help("Reuse this UUID when retrying an uncertain state change"),
        )
}

fn comment_command() -> Command {
    Command::new("comment")
        .about("Add a comment to an issue")
        .arg(
            Arg::new("number")
                .required(true)
                .value_name("NUMBER")
                .value_parser(clap::value_parser!(u64).range(1..)),
        )
        .arg(
            Arg::new("body")
                .long("body")
                .required(true)
                .value_name("BODY"),
        )
        .arg(repository_override_argument())
        .arg(server_override_argument())
        .arg(
            Arg::new("idempotency-key")
                .long("idempotency-key")
                .value_name("UUID")
                .help("Reuse this UUID when retrying an uncertain creation"),
        )
}

fn view_command() -> Command {
    Command::new("view")
        .about("View one issue")
        .arg(
            Arg::new("number")
                .required(true)
                .value_name("NUMBER")
                .value_parser(clap::value_parser!(u64).range(1..)),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(clap::ArgAction::SetTrue)
                .help("Output the complete issue as JSON"),
        )
        .arg(repository_override_argument())
        .arg(server_override_argument())
}

pub(super) async fn run(
    matches: &clap::ArgMatches,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    match matches.subcommand() {
        Some(("create", create)) => run_create(create, output).await,
        Some(("list", list)) => run_list(list, output).await,
        Some(("comment", comment)) => run_comment(comment, output).await,
        Some(("view", view)) => run_view(view, output).await,
        Some(("close", close)) => run_set_state(close, IssueState::Closed, "closed", output).await,
        Some(("reopen", reopen)) => {
            run_set_state(reopen, IssueState::Open, "reopened", output).await
        }
        _ => Err(std::io::Error::other("unknown issue command").into()),
    }
}

async fn run_view(view: &clap::ArgMatches, output: &mut impl Write) -> Result<(), Box<dyn Error>> {
    let server = server_origin(view)?;
    let (owner, repository) = local_repository::repository_identity(view, &server)?;
    let number = view
        .get_one::<u64>("number")
        .copied()
        .ok_or_else(|| std::io::Error::other("issue view requires a number"))?;
    let token = auth::access_token()?;
    let endpoint = control_endpoint_for_origin(&server, &token, REQUEST_TIMEOUT)?;
    let mut client = IssueServiceClient::connect(endpoint).await?;
    let mut request = Request::new(GetIssueRequest {
        owner: owner.as_str().to_owned(),
        repository: repository.as_str().to_owned(),
        number,
    });
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    request.set_timeout(REQUEST_TIMEOUT);
    let issue = client
        .get_issue(request)
        .await?
        .into_inner()
        .issue
        .ok_or_else(|| std::io::Error::other("Forge omitted the requested issue"))?;
    let mut comments_request = Request::new(ListIssueCommentsRequest {
        owner: owner.as_str().to_owned(),
        repository: repository.as_str().to_owned(),
        issue_number: number,
        page_size: 100,
        page_token: String::new(),
    });
    comments_request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    comments_request.set_timeout(REQUEST_TIMEOUT);
    let comments = client
        .list_issue_comments(comments_request)
        .await?
        .into_inner();
    if view.get_flag("json") {
        write_issue_json(output, &issue, &comments)?;
    } else {
        write_issue_markdown(output, &issue, &comments)?;
    }
    Ok(())
}

fn write_issue_json(
    output: &mut impl Write,
    issue: &Issue,
    comments: &ListIssueCommentsResponse,
) -> Result<(), Box<dyn Error>> {
    let state = issue_state_name(issue.state)?;
    serde_json::to_writer(
        &mut *output,
        &serde_json::json!({
            "issue_id": &issue.issue_id,
            "repository_id": &issue.repository_id,
            "number": issue.number,
            "author": &issue.author,
            "title": &issue.title,
            "body": &issue.body,
            "state": state,
            "created_at_unix_seconds": issue.created_at_unix_seconds,
            "comments": comments.comments.iter().map(comment_json).collect::<Vec<_>>(),
            "next_page_token": &comments.next_page_token,
        }),
    )?;
    writeln!(output)?;
    Ok(())
}

fn comment_json(comment: &IssueComment) -> serde_json::Value {
    serde_json::json!({
        "comment_id": &comment.comment_id,
        "issue_id": &comment.issue_id,
        "author": &comment.author,
        "body": &comment.body,
        "created_at_unix_seconds": comment.created_at_unix_seconds,
    })
}

fn write_issue_markdown(
    output: &mut impl Write,
    issue: &Issue,
    comments: &ListIssueCommentsResponse,
) -> Result<(), Box<dyn Error>> {
    let content = CollaborationContent::issue(issue.title.clone(), issue.body.clone())?;
    let state = issue_state_name(issue.state)?;
    let created_at = DateTime::from_timestamp(issue.created_at_unix_seconds, 0)
        .ok_or_else(|| std::io::Error::other("Forge returned an invalid issue timestamp"))?
        .to_rfc3339_opts(SecondsFormat::Secs, true);
    writeln!(output, "# {}", content.title())?;
    writeln!(output)?;
    writeln!(output, "- Issue: #{}", issue.number)?;
    writeln!(output, "- State: {state}")?;
    writeln!(output, "- Author: {}", issue.author)?;
    writeln!(output, "- Created: {created_at}")?;
    writeln!(output)?;
    if !content.body().is_empty() {
        write_safe_text(output, content.body())?;
        if !content.body().ends_with('\n') {
            writeln!(output)?;
        }
    }
    if !comments.comments.is_empty() {
        writeln!(output)?;
        writeln!(output, "## Comments")?;
        for comment in &comments.comments {
            write_comment_markdown(output, comment)?;
        }
    }
    if !comments.next_page_token.is_empty() {
        writeln!(output)?;
        writeln!(output, "More comments are available.")?;
    }
    Ok(())
}

fn write_comment_markdown(
    output: &mut impl Write,
    comment: &IssueComment,
) -> Result<(), Box<dyn Error>> {
    let body = IssueCommentBody::new(comment.body.clone())?;
    let created_at = DateTime::from_timestamp(comment.created_at_unix_seconds, 0)
        .ok_or_else(|| std::io::Error::other("Forge returned an invalid comment timestamp"))?
        .to_rfc3339_opts(SecondsFormat::Secs, true);
    writeln!(output)?;
    writeln!(output, "### {} · {created_at}", comment.author)?;
    writeln!(output)?;
    write_safe_text(output, body.as_str())?;
    if !body.as_str().ends_with('\n') {
        writeln!(output)?;
    }
    Ok(())
}

async fn run_comment(
    comment: &clap::ArgMatches,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let server = server_origin(comment)?;
    let (owner, repository) = local_repository::repository_identity(comment, &server)?;
    let issue_number = comment
        .get_one::<u64>("number")
        .copied()
        .ok_or_else(|| std::io::Error::other("issue comment requires a number"))?;
    let body = comment
        .get_one::<String>("body")
        .ok_or_else(|| std::io::Error::other("issue comment requires --body"))?;
    let body = IssueCommentBody::new(body.to_owned())?;
    let key = comment
        .get_one::<String>("idempotency-key")
        .map_or_else(|| Ok(Uuid::new_v4()), |value| value.parse::<Uuid>())?;
    let token = auth::access_token()?;
    let endpoint = control_endpoint_for_origin(&server, &token, REQUEST_TIMEOUT)?;
    let mut client = IssueServiceClient::connect(endpoint).await?;
    let mut request = Request::new(CreateIssueCommentRequest {
        idempotency_key: key.to_string(),
        owner: owner.as_str().to_owned(),
        repository: repository.as_str().to_owned(),
        issue_number,
        body: body.as_str().to_owned(),
    });
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    request.set_timeout(REQUEST_TIMEOUT);
    let created = client
        .create_issue_comment(request)
        .await
        .map_err(|error| {
            std::io::Error::other(format!(
                "issue comment creation failed; retry with --idempotency-key {key}: {error}"
            ))
        })?
        .into_inner()
        .comment
        .ok_or_else(|| std::io::Error::other("Forge omitted the created issue comment"))?;
    writeln!(
        output,
        "{}/{}#{} comment by {}",
        owner.as_str(),
        repository.as_str(),
        issue_number,
        created.author
    )?;
    Ok(())
}

async fn run_create(
    create: &clap::ArgMatches,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let server = server_origin(create)?;
    let (owner, repository) = local_repository::repository_identity(create, &server)?;
    let title = create
        .get_one::<String>("title")
        .ok_or_else(|| std::io::Error::other("issue create requires --title"))?;
    let body = create
        .get_one::<String>("body")
        .ok_or_else(|| std::io::Error::other("issue create requires a body value"))?;
    let content = CollaborationContent::issue(title.to_owned(), body.to_owned())?;
    let key = create
        .get_one::<String>("idempotency-key")
        .map_or_else(|| Ok(Uuid::new_v4()), |value| value.parse::<Uuid>())?;
    let token = auth::access_token()?;
    let endpoint = control_endpoint_for_origin(&server, &token, REQUEST_TIMEOUT)?;
    let mut client = IssueServiceClient::connect(endpoint).await?;
    let mut request = Request::new(CreateIssueRequest {
        idempotency_key: key.to_string(),
        owner: owner.as_str().to_owned(),
        repository: repository.as_str().to_owned(),
        title: content.title().to_owned(),
        body: content.body().to_owned(),
    });
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    request.set_timeout(REQUEST_TIMEOUT);
    let issue = client
        .create_issue(request)
        .await
        .map_err(|error| {
            std::io::Error::other(format!(
                "issue creation failed; retry with --idempotency-key {key}: {error}"
            ))
        })?
        .into_inner()
        .issue
        .ok_or_else(|| std::io::Error::other("Forge omitted the created issue"))?;
    writeln!(
        output,
        "{}/{}#{} {}",
        owner.as_str(),
        repository.as_str(),
        issue.number,
        issue.title
    )?;
    Ok(())
}

async fn run_set_state(
    matches: &clap::ArgMatches,
    state: IssueState,
    result_label: &str,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let server = server_origin(matches)?;
    let (owner, repository) = local_repository::repository_identity(matches, &server)?;
    let issue_number = matches
        .get_one::<u64>("number")
        .copied()
        .ok_or_else(|| std::io::Error::other("issue state change requires a number"))?;
    let key = matches
        .get_one::<String>("idempotency-key")
        .map_or_else(|| Ok(Uuid::new_v4()), |value| value.parse::<Uuid>())?;
    let token = auth::access_token()?;
    let endpoint = control_endpoint_for_origin(&server, &token, REQUEST_TIMEOUT)?;
    let mut client = IssueServiceClient::connect(endpoint).await?;
    let mut request = Request::new(SetIssueStateRequest {
        idempotency_key: key.to_string(),
        owner: owner.as_str().to_owned(),
        repository: repository.as_str().to_owned(),
        issue_number,
        state: state as i32,
    });
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    request.set_timeout(REQUEST_TIMEOUT);
    let result = client
        .set_issue_state(request)
        .await
        .map_err(|error| {
            std::io::Error::other(format!(
                "issue state change failed; retry with --idempotency-key {key}: {error}"
            ))
        })?
        .into_inner();
    if result.issue_number != issue_number || result.state != state as i32 {
        return Err(std::io::Error::other("Forge returned a mismatched issue state result").into());
    }
    writeln!(
        output,
        "{}/{}#{} {result_label}",
        owner.as_str(),
        repository.as_str(),
        issue_number
    )?;
    Ok(())
}

async fn run_list(list: &clap::ArgMatches, output: &mut impl Write) -> Result<(), Box<dyn Error>> {
    let server = server_origin(list)?;
    let (owner, repository) = local_repository::repository_identity(list, &server)?;
    let limit = list
        .get_one::<u32>("limit")
        .copied()
        .ok_or_else(|| std::io::Error::other("issue list requires a limit"))?;
    let state = match list.get_one::<String>("state").map(String::as_str) {
        Some("open") => IssueStateFilter::Open,
        Some("closed") => IssueStateFilter::Closed,
        Some("all") => IssueStateFilter::All,
        _ => return Err(std::io::Error::other("issue list requires a valid state").into()),
    };
    let token = auth::access_token()?;
    let endpoint = control_endpoint_for_origin(&server, &token, REQUEST_TIMEOUT)?;
    let mut client = IssueServiceClient::connect(endpoint).await?;
    let mut request = Request::new(ListIssuesRequest {
        owner: owner.as_str().to_owned(),
        repository: repository.as_str().to_owned(),
        limit,
        state: state as i32,
    });
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    request.set_timeout(REQUEST_TIMEOUT);
    let response = client.list_issues(request).await?.into_inner();
    for issue in response.issues {
        writeln!(
            output,
            "#{} [{}] {}",
            issue.number,
            issue_state_name(issue.state)?,
            issue.title
        )?;
    }
    Ok(())
}

fn issue_state_name(state: i32) -> Result<&'static str, std::io::Error> {
    match IssueState::try_from(state) {
        Ok(IssueState::Open) => Ok("open"),
        Ok(IssueState::Closed) => Ok("closed"),
        Ok(IssueState::Unspecified) | Err(_) => Err(std::io::Error::other(
            "Forge returned an invalid issue state",
        )),
    }
}
