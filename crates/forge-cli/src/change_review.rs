use std::{error::Error, io::Write};

use chrono::{DateTime, SecondsFormat};
use clap::{Arg, ArgAction, ArgGroup, Command};
use forge_core::{ActorHandle, ChangeReviewBody, RepositoryName};
use forge_protocol::v1::{
    Change, ChangeReview, ChangeReviewDecision, CreateChangeReviewRequest, GetChangeRequest,
    ListChangeReviewsRequest, ListChangeReviewsResponse,
    change_service_client::ChangeServiceClient,
};
use tonic::{Request, metadata::MetadataValue, transport::Channel};
use uuid::Uuid;

use crate::{
    REQUEST_TIMEOUT, auth, control_endpoint_for_origin, local_repository,
    repository_override_argument, server_origin, server_override_argument,
    terminal::write_safe_text,
};

pub(super) fn command() -> Command {
    Command::new("review")
        .about("Review an exact current change revision")
        .arg(
            Arg::new("number")
                .required(true)
                .value_name("NUMBER")
                .value_parser(clap::value_parser!(u64).range(1..)),
        )
        .arg(
            Arg::new("approve")
                .long("approve")
                .short('a')
                .action(ArgAction::SetTrue)
                .help("Approve the current change revision"),
        )
        .arg(
            Arg::new("request-changes")
                .long("request-changes")
                .short('r')
                .action(ArgAction::SetTrue)
                .requires("body")
                .help("Request changes with written feedback"),
        )
        .arg(
            Arg::new("comment")
                .long("comment")
                .short('c')
                .action(ArgAction::SetTrue)
                .requires("body")
                .help("Leave non-blocking review feedback"),
        )
        .group(ArgGroup::new("decision").required(true).args([
            "approve",
            "request-changes",
            "comment",
        ]))
        .arg(
            Arg::new("body")
                .long("body")
                .short('b')
                .value_name("BODY")
                .help("Review feedback; required for comments and change requests"),
        )
        .arg(
            Arg::new("revision")
                .long("revision")
                .value_name("NUMBER")
                .value_parser(clap::value_parser!(u64).range(1..))
                .help("Review this exact revision; defaults to the current revision"),
        )
        .arg(repository_override_argument())
        .arg(server_override_argument())
        .arg(
            Arg::new("idempotency-key")
                .long("idempotency-key")
                .value_name("UUID")
                .help("Reuse this UUID when retrying an uncertain review"),
        )
}

pub(super) async fn run(
    matches: &clap::ArgMatches,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let server = server_origin(matches)?;
    let (owner, repository) = local_repository::repository_identity(matches, &server)?;
    let number = matches
        .get_one::<u64>("number")
        .copied()
        .ok_or_else(|| std::io::Error::other("change review requires a number"))?;
    let decision = selected_decision(matches)?;
    let body = matches
        .get_one::<String>("body")
        .map(|body| ChangeReviewBody::new(body.to_owned()))
        .transpose()?;
    let key = matches
        .get_one::<String>("idempotency-key")
        .map_or_else(|| Ok(Uuid::new_v4()), |value| value.parse::<Uuid>())?;
    let token = auth::access_token()?;
    let endpoint = control_endpoint_for_origin(&server, &token, REQUEST_TIMEOUT)?;
    let mut client = ChangeServiceClient::connect(endpoint).await?;
    let change = get_change(&mut client, &token, &owner, &repository, number).await?;
    super::change::validate_change(&change)?;
    let revision = change
        .revision
        .as_ref()
        .ok_or_else(|| std::io::Error::other("Forge omitted the change revision"))?;
    let revision_number = matches
        .get_one::<u64>("revision")
        .copied()
        .unwrap_or(revision.number);
    let mut request = authenticated(
        &token,
        CreateChangeReviewRequest {
            idempotency_key: key.to_string(),
            owner: owner.as_str().to_owned(),
            repository: repository.as_str().to_owned(),
            change_number: number,
            revision_number,
            decision: decision.into(),
            body: body
                .as_ref()
                .map_or_else(String::new, |body| body.as_str().to_owned()),
        },
    )?;
    request.set_timeout(REQUEST_TIMEOUT);
    let review = client
        .create_change_review(request)
        .await
        .map_err(|error| {
            std::io::Error::other(format!(
                "change review failed; retry with --revision {revision_number} \
                 --idempotency-key {key}: {error}"
            ))
        })?
        .into_inner()
        .review
        .ok_or_else(|| std::io::Error::other("Forge omitted the created review"))?;
    validate_created_review(&review, &change, revision_number)?;
    let action = match decision {
        ChangeReviewDecision::Approve => "Approved",
        ChangeReviewDecision::RequestChanges => "Requested changes on",
        ChangeReviewDecision::Comment => "Reviewed",
        ChangeReviewDecision::Unspecified => unreachable!("selected decision is explicit"),
    };
    writeln!(
        output,
        "{action} {}/{}!{} revision {}",
        owner.as_str(),
        repository.as_str(),
        number,
        review.revision_number
    )?;
    Ok(())
}

pub(super) async fn list(
    client: &mut ChangeServiceClient<Channel>,
    token: &str,
    owner: &ActorHandle,
    repository: &RepositoryName,
    change_number: u64,
) -> Result<ListChangeReviewsResponse, Box<dyn Error>> {
    let mut request = authenticated(
        token,
        ListChangeReviewsRequest {
            owner: owner.as_str().to_owned(),
            repository: repository.as_str().to_owned(),
            change_number,
            page_size: 100,
            page_token: String::new(),
        },
    )?;
    request.set_timeout(REQUEST_TIMEOUT);
    Ok(client.list_change_reviews(request).await?.into_inner())
}

pub(super) async fn load_view(
    client: &mut ChangeServiceClient<Channel>,
    token: &str,
    owner: &ActorHandle,
    repository: &RepositoryName,
    number: u64,
) -> Result<(Change, ListChangeReviewsResponse), Box<dyn Error>> {
    for attempt in 0..2 {
        let change = get_change(client, token, owner, repository, number).await?;
        super::change::validate_change(&change)?;
        let reviews = list(client, token, owner, repository, number).await?;
        let revision = change
            .revision
            .as_ref()
            .ok_or_else(|| std::io::Error::other("Forge omitted the change revision"))?;
        if reviews.current_revision_number != revision.number {
            if attempt == 0 {
                continue;
            }
            return Err(std::io::Error::other(
                "change advanced while loading its reviews; retry the command",
            )
            .into());
        }
        for review in &reviews.reviews {
            validate_review(review, &change)?;
        }
        return Ok((change, reviews));
    }
    unreachable!("the bounded view load either returns or errors")
}

pub(super) fn write_markdown(
    output: &mut impl Write,
    response: &ListChangeReviewsResponse,
) -> Result<(), Box<dyn Error>> {
    if !response.reviews.is_empty() {
        writeln!(output)?;
        writeln!(output, "## Reviews")?;
    }
    for review in &response.reviews {
        let created_at = DateTime::from_timestamp(review.created_at_unix_seconds, 0)
            .ok_or_else(|| std::io::Error::other("Forge returned an invalid review timestamp"))?
            .to_rfc3339_opts(SecondsFormat::Secs, true);
        let decision = decision_label(review.decision)?;
        let freshness = if review.is_current {
            "current"
        } else {
            "stale"
        };
        writeln!(output)?;
        write!(output, "### ")?;
        write_safe_text(output, &review.reviewer)?;
        writeln!(
            output,
            " · {decision} revision {} ({freshness}) · {created_at}",
            review.revision_number
        )?;
        if !review.body.is_empty() {
            writeln!(output)?;
            write_safe_text(output, &review.body)?;
            if !review.body.ends_with('\n') {
                writeln!(output)?;
            }
        }
    }
    if !response.next_page_token.is_empty() {
        writeln!(output)?;
        writeln!(output, "More reviews are available.")?;
    }
    Ok(())
}

pub(super) fn json(
    response: &ListChangeReviewsResponse,
) -> Result<Vec<serde_json::Value>, Box<dyn Error>> {
    response
        .reviews
        .iter()
        .map(|review| {
            Ok(serde_json::json!({
                "review_id": review.review_id,
                "change_id": review.change_id,
                "revision_number": review.revision_number,
                "reviewer": review.reviewer,
                "decision": decision_name(review.decision)?,
                "body": review.body,
                "is_current": review.is_current,
                "created_at_unix_seconds": review.created_at_unix_seconds,
            }))
        })
        .collect()
}

async fn get_change(
    client: &mut ChangeServiceClient<Channel>,
    token: &str,
    owner: &ActorHandle,
    repository: &RepositoryName,
    number: u64,
) -> Result<Change, Box<dyn Error>> {
    let mut request = authenticated(
        token,
        GetChangeRequest {
            owner: owner.as_str().to_owned(),
            repository: repository.as_str().to_owned(),
            number,
        },
    )?;
    request.set_timeout(REQUEST_TIMEOUT);
    client
        .get_change(request)
        .await?
        .into_inner()
        .change
        .ok_or_else(|| std::io::Error::other("Forge omitted the requested change").into())
}

fn selected_decision(matches: &clap::ArgMatches) -> Result<ChangeReviewDecision, Box<dyn Error>> {
    if matches.get_flag("approve") {
        return Ok(ChangeReviewDecision::Approve);
    }
    if matches.get_flag("request-changes") {
        return Ok(ChangeReviewDecision::RequestChanges);
    }
    if matches.get_flag("comment") {
        return Ok(ChangeReviewDecision::Comment);
    }
    Err(std::io::Error::other("change review requires one decision").into())
}

fn validate_review(review: &ChangeReview, change: &Change) -> Result<(), Box<dyn Error>> {
    validate_review_metadata(review, change)?;
    let revision = change
        .revision
        .as_ref()
        .ok_or_else(|| std::io::Error::other("Forge omitted the change revision"))?;
    if review.is_current != (review.revision_number == revision.number) {
        return Err(std::io::Error::other("Forge returned invalid review freshness").into());
    }
    Ok(())
}

fn validate_created_review(
    review: &ChangeReview,
    change: &Change,
    requested_revision: u64,
) -> Result<(), Box<dyn Error>> {
    validate_review_metadata(review, change)?;
    if review.revision_number != requested_revision {
        return Err(std::io::Error::other("Forge returned the wrong reviewed revision").into());
    }
    Ok(())
}

fn validate_review_metadata(review: &ChangeReview, change: &Change) -> Result<(), Box<dyn Error>> {
    let _review_id = review.review_id.parse::<Uuid>()?;
    let _reviewer = ActorHandle::new(review.reviewer.clone())?;
    if review.change_id != change.change_id || review.revision_number == 0 {
        return Err(std::io::Error::other("Forge returned invalid review metadata").into());
    }
    let revision = change
        .revision
        .as_ref()
        .ok_or_else(|| std::io::Error::other("Forge omitted the change revision"))?;
    if review.revision_number > revision.number {
        return Err(std::io::Error::other("Forge returned invalid review metadata").into());
    }
    let decision = ChangeReviewDecision::try_from(review.decision)
        .map_err(|_| std::io::Error::other("Forge returned an invalid review decision"))?;
    if decision == ChangeReviewDecision::Unspecified
        || (review.body.is_empty() && decision != ChangeReviewDecision::Approve)
    {
        return Err(std::io::Error::other("Forge returned invalid review content").into());
    }
    if !review.body.is_empty() {
        let _body = ChangeReviewBody::new(review.body.clone())?;
    }
    DateTime::from_timestamp(review.created_at_unix_seconds, 0)
        .ok_or_else(|| std::io::Error::other("Forge returned an invalid review timestamp"))?;
    Ok(())
}

fn decision_label(value: i32) -> Result<&'static str, Box<dyn Error>> {
    match decision_name(value)? {
        "comment" => Ok("commented on"),
        "approve" => Ok("approved"),
        "request_changes" => Ok("requested changes on"),
        _ => unreachable!("decision name is exhaustive"),
    }
}

fn decision_name(value: i32) -> Result<&'static str, Box<dyn Error>> {
    match ChangeReviewDecision::try_from(value) {
        Ok(ChangeReviewDecision::Comment) => Ok("comment"),
        Ok(ChangeReviewDecision::Approve) => Ok("approve"),
        Ok(ChangeReviewDecision::RequestChanges) => Ok("request_changes"),
        Ok(ChangeReviewDecision::Unspecified) | Err(_) => {
            Err(std::io::Error::other("Forge returned an invalid review decision").into())
        }
    }
}

fn authenticated<T>(token: &str, message: T) -> Result<Request<T>, Box<dyn Error>> {
    let mut request = Request::new(message);
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    Ok(request)
}
