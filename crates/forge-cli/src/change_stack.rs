use std::{error::Error, io::Write};

use clap::{Arg, ArgAction, ArgGroup, Command};
use forge_protocol::v1::{
    SetChangeDependenciesRequest, SetChangeDependenciesResponse,
    change_service_client::ChangeServiceClient,
};
use tonic::{Request, metadata::MetadataValue};
use uuid::Uuid;

use crate::{
    REQUEST_TIMEOUT, auth, control_endpoint_for_origin, local_repository,
    repository_override_argument, server_origin, server_override_argument,
};

pub(super) fn command() -> Command {
    Command::new("stack")
        .about("Set a change's ordered dependencies")
        .arg(
            Arg::new("number")
                .required(true)
                .value_name("NUMBER")
                .value_parser(clap::value_parser!(u64).range(1..)),
        )
        .arg(
            Arg::new("after")
                .long("after")
                .value_name("NUMBER")
                .action(ArgAction::Append)
                .value_parser(clap::value_parser!(u64).range(1..))
                .conflicts_with("clear")
                .help("Declare a direct dependency in this order"),
        )
        .arg(
            Arg::new("clear")
                .long("clear")
                .action(ArgAction::SetTrue)
                .help("Remove every direct dependency"),
        )
        .group(
            ArgGroup::new("dependency-update")
                .required(true)
                .args(["after", "clear"]),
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
                .help("Output the complete dependency result as JSON"),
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
        .ok_or_else(|| std::io::Error::other("change stack requires a number"))?;
    let dependency_numbers: Vec<u64> = matches
        .get_many::<u64>("after")
        .map(|numbers| numbers.copied().collect())
        .unwrap_or_default();
    let key = matches
        .get_one::<String>("idempotency-key")
        .map_or_else(|| Ok(Uuid::new_v4()), |value| value.parse::<Uuid>())?;
    let token = auth::access_token()?;
    let endpoint = control_endpoint_for_origin(&server, &token, REQUEST_TIMEOUT)?;
    let mut client = ChangeServiceClient::connect(endpoint).await?;
    let mut request = Request::new(SetChangeDependenciesRequest {
        idempotency_key: key.to_string(),
        owner: owner.as_str().to_owned(),
        repository: repository.as_str().to_owned(),
        number,
        dependency_numbers: dependency_numbers.clone(),
    });
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    request.set_timeout(REQUEST_TIMEOUT);
    let response = client
        .set_change_dependencies(request)
        .await
        .map_err(|error| {
            std::io::Error::other(format!(
                "change stack update failed; retry with --idempotency-key {key}: {error}"
            ))
        })?
        .into_inner();
    validate_response(&response, number, &dependency_numbers)?;
    if matches.get_flag("json") {
        serde_json::to_writer(
            &mut *output,
            &serde_json::json!({
                "number": response.number,
                "dependency_numbers": response.dependency_numbers,
            }),
        )?;
        writeln!(output)?;
    } else if response.dependency_numbers.is_empty() {
        writeln!(
            output,
            "Cleared dependencies for {}/{}!{}",
            owner.as_str(),
            repository.as_str(),
            response.number
        )?;
    } else {
        let dependencies = response
            .dependency_numbers
            .iter()
            .map(|number| format!("!{number}"))
            .collect::<Vec<_>>()
            .join(", ");
        writeln!(
            output,
            "Stacked {}/{}!{}",
            owner.as_str(),
            repository.as_str(),
            response.number
        )?;
        writeln!(output, "- Depends on: {dependencies}")?;
    }
    Ok(())
}

fn validate_response(
    response: &SetChangeDependenciesResponse,
    number: u64,
    dependency_numbers: &[u64],
) -> Result<(), Box<dyn Error>> {
    if response.number != number || response.dependency_numbers != dependency_numbers {
        return Err(std::io::Error::other("Forge returned invalid stack metadata").into());
    }
    Ok(())
}
