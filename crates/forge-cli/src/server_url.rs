use std::error::Error;

use url::Url;

pub(super) struct ForgeServerOrigin(Url);

impl ForgeServerOrigin {
    pub(super) fn parse(server: &str) -> Result<Self, Box<dyn Error>> {
        let origin = Url::parse(server)?;
        if !origin.username().is_empty() || origin.password().is_some() {
            return Err(std::io::Error::other("Forge server must not include credentials").into());
        }
        if origin.path() != "/" || origin.query().is_some() || origin.fragment().is_some() {
            return Err(std::io::Error::other(
                "Forge server must be an origin without a path, query, or fragment",
            )
            .into());
        }
        let host = origin
            .host()
            .ok_or_else(|| std::io::Error::other("Forge server must include a host"))?;
        match origin.scheme() {
            "https" => Ok(Self(origin)),
            "http" if is_loopback_host(&host) => Ok(Self(origin)),
            "http" => Err(std::io::Error::other(
                "plaintext control API is limited to loopback servers",
            )
            .into()),
            _ => Err(std::io::Error::other("server must be an absolute HTTP(S) URL").into()),
        }
    }

    pub(super) const fn as_url(&self) -> &Url {
        &self.0
    }

    pub(super) fn as_str(&self) -> &str {
        self.0.as_str()
    }

    pub(super) fn uses_https(&self) -> bool {
        self.0.scheme() == "https"
    }

    pub(super) fn credential_origin(&self) -> &str {
        self.0.as_str().trim_end_matches('/')
    }
}

const fn is_loopback_host(host: &url::Host<&str>) -> bool {
    match host {
        url::Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
        url::Host::Ipv4(address) => address.is_loopback(),
        url::Host::Ipv6(address) => address.is_loopback(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv6_loopback_is_a_valid_plaintext_origin() -> Result<(), Box<dyn Error>> {
        let origin = ForgeServerOrigin::parse("http://[::1]:3000")?;
        assert_eq!(origin.as_str(), "http://[::1]:3000/");
        Ok(())
    }
}
