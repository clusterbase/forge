use std::{error::Error, io::Write};

use clap::{Arg, ArgAction, Command};
use forge_core::{ActorHandle, GitObjectId};
use forge_protocol::v1::{
    GetChangeRequest, MergeChangeRequest, MergeChangeResponse,
    change_service_client::ChangeServiceClient,
};
use tonic::{Request, metadata::MetadataValue};
use uuid::Uuid;

use crate::{
    REQUEST_TIMEOUT, auth,
    change::{short_object_id, validate_change},
    control_endpoint_for_origin, local_repository, repository_override_argument, server_origin,
    server_override_argument,
};

pub(super) fn command() -> Command {
    Command::new("merge")
        .about("Merge a reviewed change into the default branch")
        .arg(
            Arg::new("number")
                .required(true)
                .value_name("NUMBER")
                .value_parser(clap::value_parser!(u64).range(1..)),
        )
        .arg(repository_override_argument())
        .arg(server_override_argument())
        .arg(
            Arg::new("revision")
                .long("revision")
                .value_name("REVISION")
                .value_parser(clap::value_parser!(u64).range(1..))
                .help("Exact revision to merge; defaults to the current revision"),
        )
        .arg(
            Arg::new("idempotency-key")
                .long("idempotency-key")
                .value_name("UUID")
                .help("Reuse this UUID when retrying an uncertain merge"),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Output the complete merge result as JSON"),
        )
}

pub(super) async fn run(
    merge: &clap::ArgMatches,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let server = server_origin(merge)?;
    let (owner, repository) = local_repository::repository_identity(merge, &server)?;
    let number = merge
        .get_one::<u64>("number")
        .copied()
        .ok_or_else(|| std::io::Error::other("change merge requires a number"))?;
    let key = merge
        .get_one::<String>("idempotency-key")
        .map_or_else(|| Ok(Uuid::new_v4()), |value| value.parse::<Uuid>())?;
    let token = auth::access_token()?;
    let endpoint = control_endpoint_for_origin(&server, &token, REQUEST_TIMEOUT)?;
    let mut client = ChangeServiceClient::connect(endpoint).await?;
    let expected_revision_number = match merge.get_one::<u64>("revision") {
        Some(revision) => *revision,
        None => current_merge_revision(&mut client, &token, &owner, &repository, number).await?,
    };
    let mut request = Request::new(MergeChangeRequest {
        idempotency_key: key.to_string(),
        owner: owner.as_str().to_owned(),
        repository: repository.as_str().to_owned(),
        number,
        expected_revision_number,
    });
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    request.set_timeout(REQUEST_TIMEOUT);
    let response = client
        .merge_change(request)
        .await
        .map_err(|error| {
            std::io::Error::other(format!(
                "change merge failed; retry with --revision {expected_revision_number} --idempotency-key {key}: {error}"
            ))
        })?
        .into_inner();
    validate_merge_response(&response, number, expected_revision_number)?;
    if merge.get_flag("json") {
        serde_json::to_writer(&mut *output, &merge_json(&response))?;
        writeln!(output)?;
    } else {
        writeln!(
            output,
            "Merged {}/{}!{}",
            owner.as_str(),
            repository.as_str(),
            response.number
        )?;
        writeln!(output, "- Revision: {}", response.revision_number)?;
        writeln!(
            output,
            "- Commit: {}",
            short_object_id(&response.head_commit_id)
        )?;
        writeln!(output, "- Generation: {}", response.generation)?;
    }
    Ok(())
}

async fn current_merge_revision(
    client: &mut ChangeServiceClient<tonic::transport::Channel>,
    token: &str,
    owner: &ActorHandle,
    repository: &forge_core::RepositoryName,
    number: u64,
) -> Result<u64, Box<dyn Error>> {
    let mut request = Request::new(GetChangeRequest {
        owner: owner.as_str().to_owned(),
        repository: repository.as_str().to_owned(),
        number,
    });
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    request.set_timeout(REQUEST_TIMEOUT);
    let change = client
        .get_change(request)
        .await?
        .into_inner()
        .change
        .ok_or_else(|| std::io::Error::other("Forge omitted the change"))?;
    validate_change(&change)?;
    if change.number != number {
        return Err(std::io::Error::other("Forge returned a different change").into());
    }
    change
        .revision
        .map(|revision| revision.number)
        .ok_or_else(|| std::io::Error::other("Forge omitted the change revision").into())
}

fn validate_merge_response(
    response: &MergeChangeResponse,
    requested_number: u64,
    expected_revision_number: u64,
) -> Result<(), Box<dyn Error>> {
    let _change_id = response.change_id.parse::<Uuid>()?;
    let _repository_id = response.repository_id.parse::<Uuid>()?;
    let _head_commit_id = response.head_commit_id.parse::<GitObjectId>()?;
    if response.number != requested_number
        || response.revision_number != expected_revision_number
        || response.generation <= 0
    {
        return Err(std::io::Error::other("Forge returned invalid merge metadata").into());
    }
    Ok(())
}

fn merge_json(response: &MergeChangeResponse) -> serde_json::Value {
    serde_json::json!({
        "change_id": response.change_id,
        "repository_id": response.repository_id,
        "number": response.number,
        "revision_number": response.revision_number,
        "head_commit_id": response.head_commit_id,
        "generation": response.generation,
    })
}
