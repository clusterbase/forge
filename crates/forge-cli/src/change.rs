use std::{error::Error, io::Write, path::Path};

use chrono::{DateTime, SecondsFormat};
use clap::{Arg, ArgAction, Command};
use forge_core::{ActorHandle, CollaborationContent, GitObjectId, GitRefName};
use forge_protocol::v1::{
    Change, ChangeIssueLink, ChangeIssueRelation, ChangeSliceKind, ChangeState, ChangeSummary,
    CreateChangeRequest, ListChangesRequest, ListChangesResponse,
    change_service_client::ChangeServiceClient,
};
use tonic::{Request, metadata::MetadataValue};
use uuid::Uuid;

use crate::{
    REQUEST_TIMEOUT, auth, control_endpoint_for_origin, local_repository,
    repository_override_argument, server_origin, server_override_argument,
    terminal::write_safe_text,
};

pub(super) fn command() -> Command {
    Command::new("change")
        .about("Work with repository changes")
        .subcommand_required(true)
        .subcommand(
            Command::new("create")
                .about("Create a change from the current branch")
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
                .arg(
                    Arg::new("base")
                        .long("base")
                        .value_name("BRANCH")
                        .help("Base branch; defaults to the repository default"),
                )
                .arg(
                    Arg::new("head")
                        .long("head")
                        .value_name("BRANCH")
                        .help("Head branch; defaults to the current branch"),
                )
                .arg(issue_link_argument(
                    "relates",
                    "Link an issue as related context",
                ))
                .arg(issue_link_argument(
                    "closes",
                    "Close an issue when the change lands on the default branch",
                ))
                .arg(repository_override_argument())
                .arg(server_override_argument())
                .arg(
                    Arg::new("idempotency-key")
                        .long("idempotency-key")
                        .value_name("UUID")
                        .help("Reuse this UUID when retrying an uncertain creation"),
                )
                .arg(
                    Arg::new("json")
                        .long("json")
                        .action(ArgAction::SetTrue)
                        .help("Output the complete change as JSON"),
                ),
        )
        .subcommand(crate::change_merge::command())
        .subcommand(crate::change_review::command())
        .subcommand(crate::change_slice::command())
        .subcommand(crate::change_stack::command())
        .subcommand(list_command())
        .subcommand(view_command())
        .subcommand(crate::change_state::command(
            "close",
            "Close a change without merging",
        ))
        .subcommand(crate::change_state::command(
            "reopen",
            "Reopen a closed change",
        ))
}

fn list_command() -> Command {
    Command::new("list")
        .about("List repository changes")
        .arg(repository_override_argument())
        .arg(
            Arg::new("limit")
                .long("limit")
                .default_value("30")
                .value_parser(clap::value_parser!(u32).range(1..=100))
                .help("Maximum number of newest changes to return"),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Output complete structured JSON"),
        )
        .arg(server_override_argument())
}

fn view_command() -> Command {
    Command::new("view")
        .about("View one change")
        .arg(
            Arg::new("number")
                .required(true)
                .value_name("NUMBER")
                .value_parser(clap::value_parser!(u64).range(1..)),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Output the complete change as JSON"),
        )
        .arg(repository_override_argument())
        .arg(server_override_argument())
}

fn issue_link_argument(name: &'static str, help: &'static str) -> Arg {
    Arg::new(name)
        .long(name)
        .value_name("NUMBER")
        .action(ArgAction::Append)
        .value_parser(clap::value_parser!(u64).range(1..))
        .help(help)
}

pub(super) async fn run(
    matches: &clap::ArgMatches,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    match matches.subcommand() {
        Some(("create", create)) => run_create(create, output).await,
        Some(("merge", merge)) => crate::change_merge::run(merge, output).await,
        Some(("review", review)) => crate::change_review::run(review, output).await,
        Some(("slice", slice)) => crate::change_slice::run(slice, output).await,
        Some(("stack", stack)) => crate::change_stack::run(stack, output).await,
        Some(("list", list)) => run_list(list, output).await,
        Some(("view", view)) => run_view(view, output).await,
        Some(("close", close)) => crate::change_state::run(close, ChangeState::Closed, "closed", output).await,
        Some(("reopen", reopen)) => crate::change_state::run(reopen, ChangeState::Open, "reopened", output).await,
        _ => Err(std::io::Error::other(
            "change command requires create, merge, close, reopen, review, slice, stack, list, or view",
        )
        .into()),
    }
}

async fn run_list(list: &clap::ArgMatches, output: &mut impl Write) -> Result<(), Box<dyn Error>> {
    let server = server_origin(list)?;
    let (owner, repository) = local_repository::repository_identity(list, &server)?;
    let page_size = list
        .get_one::<u32>("limit")
        .copied()
        .ok_or_else(|| std::io::Error::other("change list requires a limit"))?;
    let token = auth::access_token()?;
    let endpoint = control_endpoint_for_origin(&server, &token, REQUEST_TIMEOUT)?;
    let mut client = ChangeServiceClient::connect(endpoint).await?;
    let mut request = Request::new(ListChangesRequest {
        owner: owner.as_str().to_owned(),
        repository: repository.as_str().to_owned(),
        page_size,
        page_token: String::new(),
    });
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    request.set_timeout(REQUEST_TIMEOUT);
    let response = client.list_changes(request).await?.into_inner();
    for change in &response.changes {
        validate_change_summary(change)?;
    }
    if list.get_flag("json") {
        write_list_json(output, &response)?;
    } else {
        write_list_markdown(output, &response.changes)?;
    }
    Ok(())
}

async fn run_view(view: &clap::ArgMatches, output: &mut impl Write) -> Result<(), Box<dyn Error>> {
    let server = server_origin(view)?;
    let (owner, repository) = local_repository::repository_identity(view, &server)?;
    let number = view
        .get_one::<u64>("number")
        .copied()
        .ok_or_else(|| std::io::Error::other("change view requires a number"))?;
    let token = auth::access_token()?;
    let endpoint = control_endpoint_for_origin(&server, &token, REQUEST_TIMEOUT)?;
    let mut client = ChangeServiceClient::connect(endpoint).await?;
    let (change, reviews) =
        crate::change_review::load_view(&mut client, &token, &owner, &repository, number).await?;
    if view.get_flag("json") {
        write_change_view_json(output, &change, &reviews)?;
    } else {
        write_view_markdown(output, &owner, &repository, &change, &reviews)?;
    }
    Ok(())
}

async fn run_create(
    create: &clap::ArgMatches,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let server = server_origin(create)?;
    let (owner, repository) = local_repository::repository_identity(create, &server)?;
    let title = required(create, "title", "change create requires --title")?;
    let body = required(create, "body", "change create requires a body value")?;
    let content = CollaborationContent::change(title.to_owned(), body.to_owned())?;
    let base_ref_name = create
        .get_one::<String>("base")
        .map(|branch| branch_ref(branch))
        .transpose()?
        .map_or_else(String::new, |name| name.as_str().to_owned());
    let head = match create.get_one::<String>("head") {
        Some(head) => head.clone(),
        None => local_repository::current_branch(Path::new("."))?.ok_or_else(|| {
            std::io::Error::other("detached HEAD has no branch to publish; pass --head BRANCH")
        })?,
    };
    let head_ref_name = branch_ref(&head)?;
    let key = create
        .get_one::<String>("idempotency-key")
        .map_or_else(|| Ok(Uuid::new_v4()), |value| value.parse::<Uuid>())?;
    let issue_links = issue_links(create);
    let token = auth::access_token()?;
    let endpoint = control_endpoint_for_origin(&server, &token, REQUEST_TIMEOUT)?;
    let mut client = ChangeServiceClient::connect(endpoint).await?;
    let mut request = Request::new(CreateChangeRequest {
        idempotency_key: key.to_string(),
        owner: owner.as_str().to_owned(),
        repository: repository.as_str().to_owned(),
        title: content.title().to_owned(),
        body: content.body().to_owned(),
        base_ref_name,
        head_ref_name: head_ref_name.as_str().to_owned(),
        issue_links,
    });
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    request.set_timeout(REQUEST_TIMEOUT);
    let change = client
        .create_change(request)
        .await
        .map_err(|error| {
            std::io::Error::other(format!(
                "change creation failed; retry with --idempotency-key {key}: {error}"
            ))
        })?
        .into_inner()
        .change
        .ok_or_else(|| std::io::Error::other("Forge omitted the created change"))?;
    validate_change(&change)?;
    if create.get_flag("json") {
        write_change_json(output, &change)?;
    } else {
        write_change_markdown(output, &owner, &repository, &change)?;
    }
    Ok(())
}

fn issue_links(matches: &clap::ArgMatches) -> Vec<ChangeIssueLink> {
    let mut links = Vec::new();
    for (name, relation) in [
        ("relates", ChangeIssueRelation::Relates),
        ("closes", ChangeIssueRelation::Closes),
    ] {
        links.extend(
            matches
                .get_many::<u64>(name)
                .into_iter()
                .flatten()
                .map(|number| ChangeIssueLink {
                    issue_number: *number,
                    relation: relation.into(),
                }),
        );
    }
    links
}

fn branch_ref(branch: &str) -> Result<GitRefName, Box<dyn Error>> {
    let branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
    Ok(GitRefName::new(format!("refs/heads/{branch}"))?)
}

pub(super) fn validate_change(change: &Change) -> Result<(), Box<dyn Error>> {
    let _change_id = change.change_id.parse::<Uuid>()?;
    let _repository_id = change.repository_id.parse::<Uuid>()?;
    let _content = CollaborationContent::change(change.title.clone(), change.body.clone())?;
    let _author = ActorHandle::new(change.author.clone())?;
    if change.number == 0 {
        return Err(std::io::Error::other("Forge returned an invalid change number").into());
    }
    let revision = change
        .revision
        .as_ref()
        .ok_or_else(|| std::io::Error::other("Forge omitted the change revision"))?;
    let _base_ref = GitRefName::new(revision.base_ref_name.clone())?;
    let _head_ref = GitRefName::new(revision.head_ref_name.clone())?;
    let _base_id = revision.base_commit_id.parse::<GitObjectId>()?;
    let _head_id = revision.head_commit_id.parse::<GitObjectId>()?;
    if revision.number == 0 || revision.base_generation <= 0 || revision.head_generation <= 0 {
        return Err(std::io::Error::other("Forge returned invalid revision metadata").into());
    }
    for link in &change.issue_links {
        if link.issue_number == 0
            || !matches!(
                ChangeIssueRelation::try_from(link.relation),
                Ok(ChangeIssueRelation::Relates | ChangeIssueRelation::Closes)
            )
        {
            return Err(std::io::Error::other("Forge returned an invalid issue link").into());
        }
    }
    if change.dependency_numbers.contains(&0) {
        return Err(std::io::Error::other("Forge returned an invalid change dependency").into());
    }
    let mut dependency_numbers = change.dependency_numbers.clone();
    dependency_numbers.sort_unstable();
    dependency_numbers.dedup();
    if dependency_numbers.len() != change.dependency_numbers.len() {
        return Err(std::io::Error::other("Forge returned duplicate change dependencies").into());
    }
    let mut slice_numbers = Vec::with_capacity(change.slices.len());
    for slice in &change.slices {
        if slice.number == 0
            || matches!(
                ChangeSliceKind::try_from(slice.kind),
                Ok(ChangeSliceKind::Unspecified) | Err(_)
            )
        {
            return Err(std::io::Error::other("Forge returned an invalid review slice").into());
        }
        slice_numbers.push(slice.number);
    }
    slice_numbers.sort_unstable();
    slice_numbers.dedup();
    if slice_numbers.len() != change.slices.len() {
        return Err(std::io::Error::other("Forge returned duplicate review slices").into());
    }
    if let Some(parent) = &change.slice_parent
        && (parent.number == 0
            || matches!(
                ChangeSliceKind::try_from(parent.kind),
                Ok(ChangeSliceKind::Unspecified) | Err(_)
            ))
    {
        return Err(std::io::Error::other("Forge returned an invalid review-slice parent").into());
    }
    let _state = change_state(change.state)?;
    Ok(())
}

fn validate_change_summary(change: &ChangeSummary) -> Result<(), Box<dyn Error>> {
    let _change_id = change.change_id.parse::<Uuid>()?;
    let _repository_id = change.repository_id.parse::<Uuid>()?;
    let _content = CollaborationContent::change(change.title.clone(), String::new())?;
    let _author = ActorHandle::new(change.author.clone())?;
    if change.number == 0 {
        return Err(
            std::io::Error::other("Forge returned an invalid change summary number").into(),
        );
    }
    let _base_ref = GitRefName::new(change.base_ref_name.clone())?;
    let _head_ref = GitRefName::new(change.head_ref_name.clone())?;
    DateTime::from_timestamp(change.created_at_unix_seconds, 0)
        .ok_or_else(|| std::io::Error::other("Forge returned an invalid change timestamp"))?;
    Ok(())
}

fn write_list_markdown(
    output: &mut impl Write,
    changes: &[ChangeSummary],
) -> Result<(), Box<dyn Error>> {
    for change in changes {
        write!(output, "- !{} ", change.number)?;
        write_safe_text(output, &change.title)?;
        write!(output, " — ")?;
        write_safe_text(output, short_branch(&change.head_ref_name))?;
        write!(output, " → ")?;
        write_safe_text(output, short_branch(&change.base_ref_name))?;
        write!(output, " — ")?;
        write_safe_text(output, &change.author)?;
        writeln!(output)?;
    }
    Ok(())
}

fn write_list_json(
    output: &mut impl Write,
    response: &ListChangesResponse,
) -> Result<(), Box<dyn Error>> {
    let changes = response
        .changes
        .iter()
        .map(|change| {
            serde_json::json!({
                "change_id": change.change_id,
                "repository_id": change.repository_id,
                "number": change.number,
                "author": change.author,
                "title": change.title,
                "base_ref_name": change.base_ref_name,
                "head_ref_name": change.head_ref_name,
                "created_at_unix_seconds": change.created_at_unix_seconds,
            })
        })
        .collect::<Vec<_>>();
    serde_json::to_writer(
        &mut *output,
        &serde_json::json!({
            "changes": changes,
            "next_page_token": response.next_page_token,
        }),
    )?;
    writeln!(output)?;
    Ok(())
}

fn write_view_markdown(
    output: &mut impl Write,
    owner: &ActorHandle,
    repository: &forge_core::RepositoryName,
    change: &Change,
    reviews: &forge_protocol::v1::ListChangeReviewsResponse,
) -> Result<(), Box<dyn Error>> {
    let revision = change
        .revision
        .as_ref()
        .ok_or_else(|| std::io::Error::other("Forge omitted the change revision"))?;
    let created_at = DateTime::from_timestamp(change.created_at_unix_seconds, 0)
        .ok_or_else(|| std::io::Error::other("Forge returned an invalid change timestamp"))?
        .to_rfc3339_opts(SecondsFormat::Secs, true);
    write!(output, "# ")?;
    write_safe_text(output, &change.title)?;
    writeln!(output)?;
    writeln!(output)?;
    writeln!(
        output,
        "- Change: {}/{}!{}",
        owner.as_str(),
        repository.as_str(),
        change.number
    )?;
    writeln!(output, "- Author: {}", change.author)?;
    writeln!(output, "- Created: {created_at}")?;
    write!(output, "- Base: ")?;
    write_safe_text(output, short_branch(&revision.base_ref_name))?;
    writeln!(output, " @ {}", short_object_id(&revision.base_commit_id))?;
    write!(output, "- Head: ")?;
    write_safe_text(output, short_branch(&revision.head_ref_name))?;
    writeln!(output, " @ {}", short_object_id(&revision.head_commit_id))?;
    writeln!(output, "- Revision: {}", revision.number)?;
    writeln!(output, "- State: {}", change_state(change.state)?)?;
    if let Some(parent) = &change.slice_parent {
        let kind = match ChangeSliceKind::try_from(parent.kind) {
            Ok(ChangeSliceKind::Required) => "required",
            Ok(ChangeSliceKind::Informational) => "informational",
            Ok(ChangeSliceKind::Unspecified) | Err(_) => {
                return Err(
                    std::io::Error::other("Forge returned an invalid review-slice parent").into(),
                );
            }
        };
        writeln!(output, "- Slice of: !{} ({kind})", parent.number)?;
    }
    if !change.dependency_numbers.is_empty() {
        let dependencies = change
            .dependency_numbers
            .iter()
            .map(|number| format!("!{number}"))
            .collect::<Vec<_>>()
            .join(", ");
        writeln!(output, "- Depends on: {dependencies}")?;
    }
    for kind in [ChangeSliceKind::Required, ChangeSliceKind::Informational] {
        let slices = change
            .slices
            .iter()
            .filter(|slice| slice.kind == i32::from(kind))
            .map(|slice| format!("!{}", slice.number))
            .collect::<Vec<_>>();
        if !slices.is_empty() {
            let label = match kind {
                ChangeSliceKind::Required => "Required slices",
                ChangeSliceKind::Informational => "Informational slices",
                ChangeSliceKind::Unspecified => unreachable!("selected kinds are explicit"),
            };
            writeln!(output, "- {label}: {}", slices.join(", "))?;
        }
    }
    write_issue_links(output, &change.issue_links)?;
    if !change.body.is_empty() {
        writeln!(output)?;
        write_safe_text(output, &change.body)?;
        if !change.body.ends_with('\n') {
            writeln!(output)?;
        }
    }
    crate::change_review::write_markdown(output, reviews)?;
    Ok(())
}

fn write_issue_links(
    output: &mut impl Write,
    links: &[ChangeIssueLink],
) -> Result<(), Box<dyn Error>> {
    for link in links {
        let label = match ChangeIssueRelation::try_from(link.relation) {
            Ok(ChangeIssueRelation::Relates) => "Relates",
            Ok(ChangeIssueRelation::Closes) => "Closes",
            _ => return Err(std::io::Error::other("Forge returned an invalid issue link").into()),
        };
        writeln!(output, "- {label}: #{}", link.issue_number)?;
    }
    Ok(())
}

fn write_change_markdown(
    output: &mut impl Write,
    owner: &forge_core::ActorHandle,
    repository: &forge_core::RepositoryName,
    change: &Change,
) -> Result<(), Box<dyn Error>> {
    let revision = change
        .revision
        .as_ref()
        .ok_or_else(|| std::io::Error::other("Forge omitted the change revision"))?;
    writeln!(output, "# {}", change.title)?;
    writeln!(output)?;
    writeln!(
        output,
        "- Change: {}/{}!{}",
        owner.as_str(),
        repository.as_str(),
        change.number
    )?;
    writeln!(
        output,
        "- Base: {} @ {}",
        short_branch(&revision.base_ref_name),
        short_object_id(&revision.base_commit_id)
    )?;
    writeln!(
        output,
        "- Head: {} @ {}",
        short_branch(&revision.head_ref_name),
        short_object_id(&revision.head_commit_id)
    )?;
    writeln!(output, "- Revision: {}", revision.number)?;
    write_issue_links(output, &change.issue_links)?;
    Ok(())
}

fn write_change_json(output: &mut impl Write, change: &Change) -> Result<(), Box<dyn Error>> {
    serde_json::to_writer(&mut *output, &change_json(change)?)?;
    writeln!(output)?;
    Ok(())
}

fn write_change_view_json(
    output: &mut impl Write,
    change: &Change,
    reviews: &forge_protocol::v1::ListChangeReviewsResponse,
) -> Result<(), Box<dyn Error>> {
    let mut value = change_json(change)?;
    let object = value
        .as_object_mut()
        .ok_or_else(|| std::io::Error::other("change JSON must be an object"))?;
    object.insert(
        "reviews".to_owned(),
        serde_json::Value::Array(crate::change_review::json(reviews)?),
    );
    object.insert(
        "reviews_next_page_token".to_owned(),
        serde_json::Value::String(reviews.next_page_token.clone()),
    );
    object.insert(
        "reviews_current_revision_number".to_owned(),
        serde_json::Value::from(reviews.current_revision_number),
    );
    serde_json::to_writer(&mut *output, &value)?;
    writeln!(output)?;
    Ok(())
}

fn change_json(change: &Change) -> Result<serde_json::Value, Box<dyn Error>> {
    let revision = change
        .revision
        .as_ref()
        .ok_or_else(|| std::io::Error::other("Forge omitted the change revision"))?;
    let issue_links = change
        .issue_links
        .iter()
        .map(|link| {
            let relation = match ChangeIssueRelation::try_from(link.relation) {
                Ok(ChangeIssueRelation::Relates) => "relates",
                Ok(ChangeIssueRelation::Closes) => "closes",
                _ => unreachable!("validated issue relation"),
            };
            serde_json::json!({
                "issue_number": link.issue_number,
                "relation": relation,
            })
        })
        .collect::<Vec<_>>();
    Ok(serde_json::json!({
        "change_id": &change.change_id,
        "repository_id": &change.repository_id,
        "number": change.number,
        "author": &change.author,
        "title": &change.title,
        "body": &change.body,
        "revision": {
            "number": revision.number,
            "base_ref_name": &revision.base_ref_name,
            "base_commit_id": &revision.base_commit_id,
            "base_generation": revision.base_generation,
            "head_ref_name": &revision.head_ref_name,
            "head_commit_id": &revision.head_commit_id,
            "head_generation": revision.head_generation,
        },
        "state": change_state(change.state)?,
        "dependency_numbers": &change.dependency_numbers,
        "slices": change
            .slices
            .iter()
            .map(crate::change_slice::slice_json)
            .collect::<Vec<_>>(),
        "slice_parent": change.slice_parent.as_ref().map(|parent| serde_json::json!({
            "number": parent.number,
            "kind": match ChangeSliceKind::try_from(parent.kind) {
                Ok(ChangeSliceKind::Required) => "required",
                Ok(ChangeSliceKind::Informational) => "informational",
                Ok(ChangeSliceKind::Unspecified) | Err(_) => "unknown",
            },
        })),
        "issue_links": issue_links,
        "created_at_unix_seconds": change.created_at_unix_seconds,
    }))
}

fn change_state(state: i32) -> Result<&'static str, Box<dyn Error>> {
    match ChangeState::try_from(state) {
        Ok(ChangeState::Open) => Ok("open"),
        Ok(ChangeState::Landed) => Ok("landed"),
        Ok(ChangeState::Closed) => Ok("closed"),
        Ok(ChangeState::Unspecified) | Err(_) => {
            Err(std::io::Error::other("Forge returned an invalid change state").into())
        }
    }
}

fn short_branch(ref_name: &str) -> &str {
    ref_name.strip_prefix("refs/heads/").unwrap_or(ref_name)
}

pub(super) fn short_object_id(object_id: &str) -> &str {
    object_id.get(..7).unwrap_or(object_id)
}

fn required<'a>(
    matches: &'a clap::ArgMatches,
    name: &str,
    message: &str,
) -> Result<&'a str, Box<dyn Error>> {
    matches
        .get_one::<String>(name)
        .map(String::as_str)
        .ok_or_else(|| std::io::Error::other(message).into())
}
