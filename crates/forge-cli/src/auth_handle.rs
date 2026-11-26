use std::{error::Error, io::Write};

use clap::{Arg, Command};
use forge_core::ActorHandle;
use forge_protocol::v1::{SetActorHandleRequest, actor_service_client::ActorServiceClient};
use tonic::{Request, metadata::MetadataValue};

use crate::{
    REQUEST_TIMEOUT, auth, control_endpoint_for_origin, required_argument, server_origin,
    server_override_argument,
};

pub(super) fn command() -> Command {
    Command::new("handle")
        .about("Claim or update your public Forge handle")
        .arg(Arg::new("handle").required(true).value_name("HANDLE"))
        .arg(server_override_argument())
}

pub(super) async fn run(
    matches: &clap::ArgMatches,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let server = server_origin(matches)?;
    let handle = required_argument(matches, "handle", "auth handle requires a handle")?;
    let handle = ActorHandle::new(handle.to_owned())?;
    let token = auth::access_token()?;
    let endpoint = control_endpoint_for_origin(&server, &token, REQUEST_TIMEOUT)?;
    let mut client = ActorServiceClient::connect(endpoint).await?;
    let mut request = Request::new(SetActorHandleRequest {
        handle: handle.as_str().to_owned(),
    });
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    request.set_timeout(REQUEST_TIMEOUT);
    let actor = client
        .set_handle(request)
        .await
        .map_err(|error| std::io::Error::other(format!("actor handle update failed: {error}")))?
        .into_inner()
        .actor
        .ok_or_else(|| std::io::Error::other("Forge omitted the updated actor"))?;
    writeln!(output, "handle {}", actor.handle)?;
    Ok(())
}
