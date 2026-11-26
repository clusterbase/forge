use std::{error::Error, time::Duration};

use tonic::transport::{Certificate, ClientTlsConfig};

use crate::auth;

pub(super) fn control_config() -> Result<Option<ClientTlsConfig>, Box<dyn Error>> {
    configured_ca().map(|configured| {
        configured.map(|ca| {
            ClientTlsConfig::new()
                .with_enabled_roots()
                .ca_certificate(Certificate::from_pem(ca.pem))
        })
    })
}

pub(super) fn http_agent(timeout: Duration) -> Result<ureq::Agent, Box<dyn Error>> {
    let mut builder = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(timeout));
    if let Some(ca) = configured_ca()? {
        builder = builder.tls_config(
            ureq::tls::TlsConfig::builder()
                .root_certs(ureq::tls::RootCerts::new_with_certs(&ca.certificates))
                .build(),
        );
    }
    Ok(builder.build().new_agent())
}

struct ConfiguredCa {
    pem: Vec<u8>,
    certificates: Vec<ureq::tls::Certificate<'static>>,
}

fn configured_ca() -> Result<Option<ConfiguredCa>, Box<dyn Error>> {
    let Some(path) = auth::ca_cert_path()? else {
        return Ok(None);
    };
    let pem = std::fs::read(&path).map_err(|error| {
        std::io::Error::other(format!(
            "could not read Forge CA {}: {error}",
            path.display()
        ))
    })?;
    let certificates = ureq::tls::parse_pem(&pem)
        .filter_map(|item| match item {
            Ok(ureq::tls::PemItem::Certificate(certificate)) => Some(Ok(certificate)),
            Ok(_) => None,
            Err(error) => Some(Err(error)),
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| std::io::Error::other(format!("could not parse Forge CA: {error}")))?;
    if certificates.is_empty() {
        return Err(std::io::Error::other("Forge CA contains no certificates").into());
    }
    Ok(Some(ConfiguredCa { pem, certificates }))
}
