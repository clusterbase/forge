use crate::{
    REQUEST_TIMEOUT, auth, control_endpoint_for_origin, local_repository,
    repository_override_argument, server_origin, server_override_argument,
};
use clap::{Arg, Command};
use forge_protocol::v1::{
    ChangeState, SetChangeStateRequest, change_service_client::ChangeServiceClient,
};
use std::{error::Error, io::Write};
use tonic::{Request, metadata::MetadataValue};
use uuid::Uuid;
pub(super) fn command(name: &'static str, about: &'static str) -> Command {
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

pub(super) async fn run(
    matches: &clap::ArgMatches,
    state: ChangeState,
    result_label: &str,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let server = server_origin(matches)?;
    let (owner, repository) = local_repository::repository_identity(matches, &server)?;
    let change_number = matches
        .get_one::<u64>("number")
        .copied()
        .ok_or_else(|| std::io::Error::other("change lifecycle operation requires a number"))?;
    let key = matches
        .get_one::<String>("idempotency-key")
        .map_or_else(|| Ok(Uuid::new_v4()), |value| value.parse::<Uuid>())?;
    let token = auth::access_token()?;
    let endpoint = control_endpoint_for_origin(&server, &token, REQUEST_TIMEOUT)?;
    let mut client = ChangeServiceClient::connect(endpoint).await?;
    let mut request = Request::new(SetChangeStateRequest {
        idempotency_key: key.to_string(),
        owner: owner.as_str().to_owned(),
        repository: repository.as_str().to_owned(),
        change_number,
        state: state as i32,
    });
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    request.set_timeout(REQUEST_TIMEOUT);
    let result = client
        .set_change_state(request)
        .await
        .map_err(|error| {
            std::io::Error::other(format!(
                "change lifecycle operation failed; retry with --idempotency-key {key}: {error}"
            ))
        })?
        .into_inner();
    if result.change_number != change_number || result.state != state as i32 {
        return Err(
            std::io::Error::other("Forge returned a mismatched change state result").into(),
        );
    }
    writeln!(
        output,
        "{}/{}#{} {result_label}",
        owner.as_str(),
        repository.as_str(),
        change_number
    )?;
    Ok(())
}
