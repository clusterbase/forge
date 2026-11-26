use std::{error::Error, io::Write};

use clap::{Arg, ArgAction, ArgGroup, Command};
use forge_protocol::v1::{
    ChangeSlice, ChangeSliceKind, SetChangeSlicesRequest, SetChangeSlicesResponse,
    change_service_client::ChangeServiceClient,
};
use tonic::{Request, metadata::MetadataValue};
use uuid::Uuid;

use crate::{
    REQUEST_TIMEOUT, auth, control_endpoint_for_origin, local_repository,
    repository_override_argument, server_origin, server_override_argument,
};

pub(super) fn command() -> Command {
    Command::new("slice")
        .about("Set a parent change's review slices")
        .arg(
            Arg::new("parent")
                .required(true)
                .value_name("PARENT")
                .value_parser(clap::value_parser!(u64).range(1..)),
        )
        .arg(slice_argument(
            "required",
            "Add a review slice that must be approved before the parent merges",
        ))
        .arg(slice_argument(
            "informational",
            "Add a non-blocking review slice",
        ))
        .arg(
            Arg::new("clear")
                .long("clear")
                .action(ArgAction::SetTrue)
                .help("Remove every review slice"),
        )
        .group(
            ArgGroup::new("slice-update")
                .required(true)
                .multiple(true)
                .args(["required", "informational", "clear"]),
        )
        .arg(repository_override_argument())
        .arg(server_override_argument())
        .arg(
            Arg::new("idempotency-key")
                .long("idempotency-key")
                .value_name("UUID")
                .help("Reuse this UUID when retrying an uncertain update"),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Output the complete review-slice result as JSON"),
        )
}

fn slice_argument(name: &'static str, help: &'static str) -> Arg {
    Arg::new(name)
        .long(name)
        .value_name("NUMBER")
        .action(ArgAction::Append)
        .value_parser(clap::value_parser!(u64).range(1..))
        .conflicts_with("clear")
        .help(help)
}

pub(super) async fn run(
    matches: &clap::ArgMatches,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let server = server_origin(matches)?;
    let (owner, repository) = local_repository::repository_identity(matches, &server)?;
    let parent_number = matches
        .get_one::<u64>("parent")
        .copied()
        .ok_or_else(|| std::io::Error::other("change slice requires a parent number"))?;
    let mut slices = selected_slices(matches);
    slices.sort_unstable_by_key(|slice| slice.number);
    let key = matches
        .get_one::<String>("idempotency-key")
        .map_or_else(|| Ok(Uuid::new_v4()), |value| value.parse::<Uuid>())?;
    let token = auth::access_token()?;
    let endpoint = control_endpoint_for_origin(&server, &token, REQUEST_TIMEOUT)?;
    let mut client = ChangeServiceClient::connect(endpoint).await?;
    let mut request = Request::new(SetChangeSlicesRequest {
        idempotency_key: key.to_string(),
        owner: owner.as_str().to_owned(),
        repository: repository.as_str().to_owned(),
        parent_number,
        slices: slices.clone(),
    });
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    request.set_timeout(REQUEST_TIMEOUT);
    let response = client
        .set_change_slices(request)
        .await
        .map_err(|error| {
            std::io::Error::other(format!(
                "change slice update failed; retry with --idempotency-key {key}: {error}"
            ))
        })?
        .into_inner();
    validate_response(&response, parent_number, &slices)?;
    if matches.get_flag("json") {
        serde_json::to_writer(&mut *output, &response_json(&response))?;
        writeln!(output)?;
    } else {
        write_markdown(output, &owner, &repository, &response)?;
    }
    Ok(())
}

fn selected_slices(matches: &clap::ArgMatches) -> Vec<ChangeSlice> {
    let mut slices = Vec::new();
    for (name, kind) in [
        ("required", ChangeSliceKind::Required),
        ("informational", ChangeSliceKind::Informational),
    ] {
        slices.extend(
            matches
                .get_many::<u64>(name)
                .into_iter()
                .flatten()
                .map(|number| ChangeSlice {
                    number: *number,
                    kind: kind.into(),
                }),
        );
    }
    slices
}

fn validate_response(
    response: &SetChangeSlicesResponse,
    parent_number: u64,
    slices: &[ChangeSlice],
) -> Result<(), Box<dyn Error>> {
    if response.parent_number != parent_number || response.slices != slices {
        return Err(std::io::Error::other("Forge returned invalid review-slice metadata").into());
    }
    for slice in &response.slices {
        if slice.number == 0
            || matches!(
                ChangeSliceKind::try_from(slice.kind),
                Ok(ChangeSliceKind::Unspecified) | Err(_)
            )
        {
            return Err(
                std::io::Error::other("Forge returned invalid review-slice metadata").into(),
            );
        }
    }
    Ok(())
}

fn response_json(response: &SetChangeSlicesResponse) -> serde_json::Value {
    serde_json::json!({
        "parent_number": response.parent_number,
        "slices": response.slices.iter().map(slice_json).collect::<Vec<_>>(),
    })
}

pub(super) fn slice_json(slice: &ChangeSlice) -> serde_json::Value {
    serde_json::json!({
        "number": slice.number,
        "kind": match ChangeSliceKind::try_from(slice.kind) {
            Ok(ChangeSliceKind::Required) => "required",
            Ok(ChangeSliceKind::Informational) => "informational",
            Ok(ChangeSliceKind::Unspecified) | Err(_) => "unknown",
        },
    })
}

fn write_markdown(
    output: &mut impl Write,
    owner: &forge_core::ActorHandle,
    repository: &forge_core::RepositoryName,
    response: &SetChangeSlicesResponse,
) -> Result<(), std::io::Error> {
    if response.slices.is_empty() {
        return writeln!(
            output,
            "Cleared review slices for {}/{}!{}",
            owner.as_str(),
            repository.as_str(),
            response.parent_number
        );
    }
    writeln!(
        output,
        "Composed review slices for {}/{}!{}",
        owner.as_str(),
        repository.as_str(),
        response.parent_number
    )?;
    for kind in [ChangeSliceKind::Required, ChangeSliceKind::Informational] {
        let numbers = response
            .slices
            .iter()
            .filter(|slice| slice.kind == i32::from(kind))
            .map(|slice| format!("!{}", slice.number))
            .collect::<Vec<_>>();
        if !numbers.is_empty() {
            let label = match kind {
                ChangeSliceKind::Required => "Required",
                ChangeSliceKind::Informational => "Informational",
                ChangeSliceKind::Unspecified => unreachable!("selected kinds are explicit"),
            };
            writeln!(output, "- {label}: {}", numbers.join(", "))?;
        }
    }
    Ok(())
}
