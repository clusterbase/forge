use std::{error::Error, io::Write};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, SecondsFormat};
use clap::{Arg, ArgAction, Command};
use forge_core::{
    ActorHandle, MAX_REF_NAME_BYTES, RepositoryAuditOperation, RepositoryAuditOutcome,
};
use forge_protocol::v1::{
    ListRepositoryAuditEventsRequest, ListRepositoryAuditEventsResponse, RepositoryAuditEvent,
    WatchRepositoryEventsRequest, WatchRepositoryEventsResponse,
    repository_service_client::RepositoryServiceClient,
};
use tonic::{Request, metadata::MetadataValue};
use uuid::Uuid;

use crate::{
    REQUEST_TIMEOUT, auth, control_endpoint_for_origin, local_repository,
    repository_override_argument, server_origin, server_override_argument,
    terminal::write_safe_text,
};

const MAX_EVENT_CURSOR_BYTES: usize = 96;

pub(super) fn command() -> Command {
    Command::new("audit")
        .about("Inspect repository mutation history")
        .subcommand_required(true)
        .subcommand(
            Command::new("list")
                .about("List newest repository mutation events")
                .arg(repository_override_argument())
                .arg(server_override_argument())
                .arg(
                    Arg::new("limit")
                        .long("limit")
                        .default_value("50")
                        .value_parser(clap::value_parser!(u32).range(1..=100))
                        .help("Maximum number of events to return"),
                )
                .arg(
                    Arg::new("page-token")
                        .long("page-token")
                        .value_name("TOKEN")
                        .default_value("")
                        .help("Continue from a previous audit page"),
                )
                .arg(
                    Arg::new("json")
                        .long("json")
                        .action(ArgAction::SetTrue)
                        .help("Output complete structured JSON"),
                ),
        )
        .subcommand(
            Command::new("watch")
                .about("Watch durable repository mutation events")
                .arg(repository_override_argument())
                .arg(server_override_argument())
                .arg(
                    Arg::new("cursor")
                        .long("cursor")
                        .value_name("CURSOR")
                        .default_value("")
                        .help("Resume after a cursor printed by this command"),
                ),
        )
}

pub(super) async fn run(
    matches: &clap::ArgMatches,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    match matches.subcommand() {
        Some(("list", list)) => list_events(list, output).await,
        Some(("watch", watch)) => watch_events(watch, output).await,
        _ => Err(std::io::Error::other("audit command requires list or watch").into()),
    }
}

async fn list_events(
    list: &clap::ArgMatches,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let server = server_origin(list)?;
    let (owner, repository) = local_repository::repository_identity(list, &server)?;
    let limit = list
        .get_one::<u32>("limit")
        .copied()
        .ok_or_else(|| std::io::Error::other("audit list requires a limit"))?;
    let page_token = list
        .get_one::<String>("page-token")
        .ok_or_else(|| std::io::Error::other("audit list requires a page token value"))?;
    let token = auth::access_token()?;
    let endpoint = control_endpoint_for_origin(&server, &token, REQUEST_TIMEOUT)?;
    let mut client = RepositoryServiceClient::connect(endpoint).await?;
    let mut request = Request::new(ListRepositoryAuditEventsRequest {
        owner: owner.as_str().to_owned(),
        name: repository.as_str().to_owned(),
        page_size: limit,
        page_token: page_token.clone(),
    });
    request.set_timeout(REQUEST_TIMEOUT);
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    let response = client
        .list_repository_audit_events(request)
        .await?
        .into_inner();
    validate_response(&response)?;
    if list.get_flag("json") {
        write_json(output, &response)?;
    } else {
        write_markdown(output, &response.events)?;
        if !response.next_page_token.is_empty() {
            writeln!(output, "next-page-token: {}", response.next_page_token)?;
        }
    }
    Ok(())
}

async fn watch_events(
    watch: &clap::ArgMatches,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let server = server_origin(watch)?;
    let (owner, repository) = local_repository::repository_identity(watch, &server)?;
    let cursor = watch
        .get_one::<String>("cursor")
        .ok_or_else(|| std::io::Error::other("audit watch requires a cursor value"))?;
    let token = auth::access_token()?;
    let endpoint = control_endpoint_for_origin(&server, &token, REQUEST_TIMEOUT)?;
    let mut client = RepositoryServiceClient::connect(endpoint).await?;
    let mut request = Request::new(WatchRepositoryEventsRequest {
        owner: owner.as_str().to_owned(),
        name: repository.as_str().to_owned(),
        cursor: cursor.clone(),
    });
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    let mut stream = client.watch_repository_events(request).await?.into_inner();
    let initial = stream
        .message()
        .await?
        .ok_or_else(|| std::io::Error::other("Forge event stream omitted its checkpoint"))?;
    if initial.event.is_some() {
        return Err(std::io::Error::other("Forge event stream omitted its checkpoint").into());
    }
    write_watch_item(output, &initial)?;
    let mut previous_cursor = initial.cursor;
    let mut previous_sequence = None;
    while let Some(item) = stream.message().await? {
        let event = item
            .event
            .as_ref()
            .ok_or_else(|| std::io::Error::other("Forge event stream returned an empty event"))?;
        validate_event(event)?;
        if previous_sequence.is_some_and(|previous| previous >= event.sequence) {
            return Err(std::io::Error::other("Forge returned unordered event metadata").into());
        }
        if item.cursor == previous_cursor {
            return Err(std::io::Error::other("Forge returned a repeated event cursor").into());
        }
        write_watch_item(output, &item)?;
        previous_sequence = Some(event.sequence);
        previous_cursor = item.cursor;
    }
    Err(std::io::Error::other(format!(
        "Forge event stream ended unexpectedly; resume with --cursor {previous_cursor}"
    ))
    .into())
}

fn write_watch_item(
    output: &mut impl Write,
    item: &WatchRepositoryEventsResponse,
) -> Result<(), Box<dyn Error>> {
    validate_event_cursor(&item.cursor)?;
    if let Some(event) = &item.event {
        write_markdown_event(output, event)?;
    }
    writeln!(output, "cursor: {}", item.cursor)?;
    output.flush()?;
    Ok(())
}

fn validate_event_cursor(cursor: &str) -> Result<(), Box<dyn Error>> {
    if cursor.is_empty()
        || cursor.len() > MAX_EVENT_CURSOR_BYTES
        || !cursor
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Err(std::io::Error::other("Forge returned an invalid event cursor").into());
    }
    Ok(())
}

fn validate_response(response: &ListRepositoryAuditEventsResponse) -> Result<(), Box<dyn Error>> {
    validate_page_token(&response.next_page_token)?;
    let mut previous_sequence = None;
    for event in &response.events {
        validate_event(event)?;
        if previous_sequence.is_some_and(|previous| previous <= event.sequence) {
            return Err(std::io::Error::other("Forge returned invalid audit metadata").into());
        }
        previous_sequence = Some(event.sequence);
    }
    Ok(())
}

fn validate_event(event: &RepositoryAuditEvent) -> Result<(), Box<dyn Error>> {
    let outcome = RepositoryAuditOutcome::from_persisted(&event.outcome)
        .ok_or_else(|| std::io::Error::other("Forge returned an invalid audit outcome"))?;
    if event.sequence == 0
        || event.repository_id.parse::<Uuid>().is_err()
        || event.actor_id.parse::<Uuid>().is_err()
        || ActorHandle::new(event.actor.clone()).is_err()
        || RepositoryAuditOperation::from_persisted(&event.operation).is_none()
        || event.target.is_empty()
        || event.target.len() > usize::try_from(MAX_REF_NAME_BYTES).unwrap_or(usize::MAX)
        || event
            .idempotency_key
            .as_deref()
            .is_some_and(|key| key.parse::<Uuid>().is_err())
        || DateTime::from_timestamp(event.created_at_unix_seconds, 0).is_none()
        || matches!(outcome, RepositoryAuditOutcome::Accepted) != event.reason.is_none()
        || event.reason.as_deref().is_some_and(str::is_empty)
    {
        return Err(std::io::Error::other("Forge returned invalid audit metadata").into());
    }
    Ok(())
}

fn validate_page_token(token: &str) -> Result<(), Box<dyn Error>> {
    if token.is_empty() {
        return Ok(());
    }
    let decoded = URL_SAFE_NO_PAD
        .decode(token)
        .map_err(|_| std::io::Error::other("Forge returned an invalid audit page token"))?;
    let bytes: [u8; 8] = decoded
        .try_into()
        .map_err(|_| std::io::Error::other("Forge returned an invalid audit page token"))?;
    if u64::from_be_bytes(bytes) == 0 {
        return Err(std::io::Error::other("Forge returned an invalid audit page token").into());
    }
    Ok(())
}

fn write_markdown(
    output: &mut impl Write,
    events: &[RepositoryAuditEvent],
) -> Result<(), Box<dyn Error>> {
    for event in events {
        write_markdown_event(output, event)?;
    }
    Ok(())
}

fn write_markdown_event(
    output: &mut impl Write,
    event: &RepositoryAuditEvent,
) -> Result<(), Box<dyn Error>> {
    let created_at = DateTime::from_timestamp(event.created_at_unix_seconds, 0)
        .ok_or_else(|| std::io::Error::other("Forge returned an invalid audit timestamp"))?
        .to_rfc3339_opts(SecondsFormat::Secs, true);
    write!(
        output,
        "- {created_at} {} {} ",
        event.outcome, event.operation
    )?;
    write_safe_text(output, &event.target)?;
    write!(output, " by ")?;
    write_safe_text(output, &event.actor)?;
    if let Some(reason) = &event.reason {
        write!(output, " (")?;
        write_safe_text(output, reason)?;
        write!(output, ")")?;
    }
    writeln!(output, " [actor: {}]", event.actor_id)?;
    Ok(())
}

fn write_json(
    output: &mut impl Write,
    response: &ListRepositoryAuditEventsResponse,
) -> Result<(), Box<dyn Error>> {
    let events = response
        .events
        .iter()
        .map(|event| {
            serde_json::json!({
                "sequence": event.sequence,
                "repository_id": event.repository_id,
                "actor_id": event.actor_id,
                "actor": event.actor,
                "operation": event.operation,
                "outcome": event.outcome,
                "target": event.target,
                "reason": event.reason,
                "idempotency_key": event.idempotency_key,
                "created_at_unix_seconds": event.created_at_unix_seconds,
            })
        })
        .collect::<Vec<_>>();
    serde_json::to_writer(
        &mut *output,
        &serde_json::json!({
            "events": events,
            "next_page_token": response.next_page_token,
        }),
    )?;
    writeln!(output)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use forge_protocol::v1::{ListRepositoryAuditEventsResponse, RepositoryAuditEvent};

    use super::{validate_response, write_markdown};

    fn event(sequence: u64, outcome: &str, reason: Option<&str>) -> RepositoryAuditEvent {
        RepositoryAuditEvent {
            sequence,
            repository_id: "40000000-0000-0000-0000-000000000141".to_owned(),
            actor_id: "40000000-0000-0000-0000-000000000141".to_owned(),
            actor: "creator".to_owned(),
            operation: "issue.create".to_owned(),
            outcome: outcome.to_owned(),
            target: "#1".to_owned(),
            reason: reason.map(str::to_owned),
            idempotency_key: Some("60000000-0000-0000-0000-000000000141".to_owned()),
            created_at_unix_seconds: 1_700_000_000,
        }
    }

    #[test]
    fn audit_output_distinguishes_accepted_and_rejected_events()
    -> Result<(), Box<dyn std::error::Error>> {
        let response = ListRepositoryAuditEventsResponse {
            events: vec![
                event(2, "rejected", Some("permission_denied")),
                event(1, "accepted", None),
            ],
            next_page_token: "AAAAAAAAAAE".to_owned(),
        };
        validate_response(&response)?;
        let mut output = Vec::new();
        write_markdown(&mut output, &response.events)?;
        assert_eq!(
            String::from_utf8(output)?,
            "- 2023-11-14T22:13:20Z rejected issue.create #1 by creator (permission_denied) \
             [actor: 40000000-0000-0000-0000-000000000141]\n\
             - 2023-11-14T22:13:20Z accepted issue.create #1 by creator \
             [actor: 40000000-0000-0000-0000-000000000141]\n"
        );
        Ok(())
    }

    #[test]
    fn audit_validation_rejects_inconsistent_metadata() {
        for response in [
            ListRepositoryAuditEventsResponse {
                events: vec![event(1, "accepted", Some("impossible"))],
                next_page_token: String::new(),
            },
            ListRepositoryAuditEventsResponse {
                events: vec![event(1, "rejected", None)],
                next_page_token: String::new(),
            },
            ListRepositoryAuditEventsResponse {
                events: vec![event(1, "unknown", None)],
                next_page_token: String::new(),
            },
        ] {
            assert!(validate_response(&response).is_err());
        }

        let mut long_target = event(1, "accepted", None);
        long_target.target = "r".repeat(1_024);
        assert!(
            validate_response(&ListRepositoryAuditEventsResponse {
                events: vec![long_target],
                next_page_token: String::new(),
            })
            .is_ok()
        );
        assert!(
            validate_response(&ListRepositoryAuditEventsResponse {
                events: vec![event(1, "accepted", None)],
                next_page_token: "hostile\npage".to_owned(),
            })
            .is_err()
        );
    }
}
