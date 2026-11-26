use std::{error::Error, io::Write, time::Duration};

use url::Url;

use crate::tls;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) async fn check(server: &str, output: &mut impl Write) -> Result<(), Box<dyn Error>> {
    let server = Url::parse(server)?;
    let uses_https = match server.scheme() {
        "https" if server.host_str().is_some() => true,
        "http" if server.host_str().is_some() => false,
        _ => {
            return Err(std::io::Error::other("server must be an absolute HTTP(S) URL").into());
        }
    };
    let health_url = format!("{}/health", server.as_str().trim_end_matches('/'));
    let agent = if uses_https {
        tls::http_agent(REQUEST_TIMEOUT)?
    } else {
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(REQUEST_TIMEOUT))
            .build()
            .new_agent()
    };
    let status = tokio::task::spawn_blocking(move || {
        agent
            .get(health_url)
            .call()
            .map(|response| response.status())
            .map_err(|error| error.to_string())
    })
    .await?
    .map_err(std::io::Error::other)?;

    if status.as_u16() != 200 {
        return Err(std::io::Error::other(format!("Forge health check returned {status}")).into());
    }
    writeln!(output, "healthy")?;
    Ok(())
}
