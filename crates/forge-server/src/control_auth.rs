use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::access_token::{AccessTokenVerifier, AuthError, VerifiedIdentity};
use forge_postgres::find_hydra_actor;
use tokio_postgres::Client;
use tonic::{Request, Status};
use uuid::Uuid;

const MAX_CONTROL_TOKEN_BYTES: usize = 8 * 1_024;

#[cfg(test)]
pub(super) fn unused_control_authenticator() -> Result<ControlAuthenticator, AuthError> {
    AccessTokenVerifier::new(
        "http://127.0.0.1:1",
        "forge-test",
        "http://127.0.0.1:1/jwks",
    )
    .map(ControlAuthenticator::new)
}

/// Hydra token verifier used by Forge's browser and native control APIs.
#[derive(Clone)]
pub struct ControlAuthenticator {
    verifier: AccessTokenVerifier,
    pub(super) membership: Option<crate::organization_access::Membership>,
    vm_identity: Option<crate::vm_identity::VmIdentityResolver>,
}

impl ControlAuthenticator {
    /// Creates a control-plane authenticator from a configured Hydra verifier.
    #[must_use]
    pub const fn new(verifier: AccessTokenVerifier) -> Self {
        Self {
            verifier,
            vm_identity: None,
            membership: None,
        }
    }

    /// Configures the authenticated Infra VM identity lookup.
    ///
    /// # Errors
    /// Returns an error for an invalid HTTPS endpoint, CA, or HTTP client configuration.
    pub fn with_vm_identity(
        mut self,
        endpoint: &str,
        ca_cert: Option<&std::path::Path>,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        self.vm_identity = Some(crate::vm_identity::VmIdentityResolver::new(
            endpoint, ca_cert,
        )?);
        Ok(self)
    }

    /// Configures live repository membership checks against the organization directory.
    ///
    /// # Errors
    /// Rejects empty service credentials and invalid HTTPS endpoints.
    pub fn with_membership(
        mut self,
        url: &str,
        token: String,
        ca: Option<&std::path::Path>,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        self.membership = Some(crate::organization_access::Membership::new(url, token, ca)?);
        Ok(self)
    }

    pub(crate) async fn authenticate<T: Sync>(
        &self,
        request: &Request<T>,
        database: &Client,
    ) -> Result<Uuid, Status> {
        let subject = self.verify_subject(request).await?;
        actor_id(database, &subject).await
    }

    pub(crate) async fn authenticate_expiring<T: Sync>(
        &self,
        request: &Request<T>,
        database: &Client,
    ) -> Result<(Uuid, Duration), Status> {
        let (actor, expiry) = self.authenticate_deadline(request, database).await?;
        let remaining = expiry
            .duration_since(SystemTime::now())
            .map_err(|_| Status::unauthenticated("invalid Hydra access token"))?;
        Ok((actor, remaining))
    }

    pub(crate) async fn authenticate_deadline<T: Sync>(
        &self,
        request: &Request<T>,
        database: &Client,
    ) -> Result<(Uuid, SystemTime), Status> {
        let context = self.verify_context(request).await?;
        let expires_at = context.exp;
        let (subject, _) = self.resolve_subject(request, context).await?;
        validate_subject(&subject)?;
        let actor_id = actor_id(database, &subject).await?;
        let expiry = UNIX_EPOCH
            .checked_add(Duration::from_secs(expires_at))
            .ok_or_else(|| Status::unauthenticated("invalid Hydra access token"))?;
        Ok((actor_id, expiry))
    }

    pub(crate) async fn verify_subject<T: Sync>(
        &self,
        request: &Request<T>,
    ) -> Result<String, Status> {
        let context = self.verify_context(request).await?;
        Ok(self.resolve_subject(request, context).await?.0)
    }

    pub(super) async fn repository_identity<T: Sync>(
        &self,
        request: &Request<T>,
    ) -> Result<(String, Option<Uuid>, u64), Status> {
        let context = self.verify_context(request).await?;
        let expiry = context.exp;
        let (subject, organization) = self.resolve_subject(request, context).await?;
        Ok((subject, organization, expiry))
    }

    async fn resolve_subject<T: Sync>(
        &self,
        request: &Request<T>,
        context: VerifiedIdentity,
    ) -> Result<(String, Option<Uuid>), Status> {
        validate_subject(&context.subject)?;
        if is_machine_candidate(&context)? {
            if !crate::vm_identity::is_forge_machine(&context) {
                return Err(Status::unauthenticated("invalid Forge VM credential"));
            }
            let resolver = self
                .vm_identity
                .as_ref()
                .ok_or_else(|| Status::unauthenticated("Forge VM identity is not configured"))?;
            let (subject, org) = resolver.resolve(bearer_token(request)?).await?;
            return Ok((subject, Some(org)));
        }
        Ok((context.subject, None))
    }

    pub(crate) async fn verify_human_subject<T: Sync>(
        &self,
        request: &Request<T>,
    ) -> Result<String, Status> {
        let context = self.verify_context(request).await?;
        validate_subject(&context.subject)?;
        if is_machine_candidate(&context)? {
            return Err(Status::unauthenticated(
                "service credentials cannot claim a human handle",
            ));
        }
        Ok(context.subject)
    }

    async fn verify_context<T: Sync>(
        &self,
        request: &Request<T>,
    ) -> Result<VerifiedIdentity, Status> {
        let token = bearer_token(request)?;
        let context = self
            .verifier
            .verify(token)
            .await
            .map_err(|error| map_auth_error(&error))?;
        Ok(context)
    }
}

fn is_machine_candidate(context: &VerifiedIdentity) -> Result<bool, Status> {
    Ok(
        context.client_id.as_deref() == Some(context.subject.as_str())
            || context
                .scopes()
                .map_err(|error| map_auth_error(&error))?
                .contains(&"forge"),
    )
}

fn bearer_token<T>(request: &Request<T>) -> Result<&str, Status> {
    let authorization = request
        .metadata()
        .get("authorization")
        .ok_or_else(|| Status::unauthenticated("missing Hydra access token"))?
        .to_str()
        .map_err(|_| Status::unauthenticated("invalid Hydra access token"))?;
    let (scheme, token) = authorization
        .split_once(' ')
        .ok_or_else(|| Status::unauthenticated("invalid access token"))?;
    if !scheme.eq_ignore_ascii_case("Bearer")
        || token.is_empty()
        || token.contains(char::is_whitespace)
    {
        return Err(Status::unauthenticated("invalid access token"));
    }
    if token.len() > MAX_CONTROL_TOKEN_BYTES {
        return Err(Status::unauthenticated("invalid Hydra access token"));
    }
    Ok(token)
}

async fn actor_id(database: &Client, subject: &str) -> Result<Uuid, Status> {
    find_hydra_actor(database, subject)
        .await
        .map_err(|_| Status::internal("identity lookup failed"))?
        .ok_or_else(|| Status::failed_precondition(forge_protocol::HANDLE_REQUIRED))
}

fn validate_subject(subject: &str) -> Result<(), Status> {
    if subject.is_empty() || subject.len() > 255 {
        return Err(Status::unauthenticated("invalid Hydra subject"));
    }
    Ok(())
}

fn map_auth_error(error: &AuthError) -> Status {
    if matches!(error, AuthError::Unavailable) {
        Status::unavailable("Hydra token verification is unavailable")
    } else {
        Status::unauthenticated("invalid Hydra access token")
    }
}

#[cfg(test)]
mod tests {
    use crate::access_token::AuthError;
    use tonic::Code;

    use super::map_auth_error;

    #[test]
    fn verification_outages_are_not_reported_as_bad_credentials() {
        let unavailable = map_auth_error(&AuthError::Unavailable);
        let rejected = map_auth_error(&AuthError::Rejected);

        assert_eq!(unavailable.code(), Code::Unavailable);
        assert_eq!(rejected.code(), Code::Unauthenticated);
    }

    #[test]
    fn machine_candidates_cannot_claim_human_handles()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
            let server = crate::test_tokens::jwks_server().await;
            let verifier = crate::access_token::AccessTokenVerifier::new(&server.uri(), crate::test_tokens::TEST_AUDIENCE,
                &format!("{}/.well-known/jwks.json", server.uri()))?;
            let auth = super::ControlAuthenticator::new(verifier);
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
            for (subject, client, scope) in [("machine","machine","forge"), ("user","client","forge"), ("machine","machine","forge ccp")] {
                let token = crate::test_tokens::sign(&serde_json::json!({"iss":server.uri(),"aud":crate::test_tokens::TEST_AUDIENCE,
                    "sub":subject,"client_id":client,"scope":scope,"exp":now+300}),false)?;
                let mut request = tonic::Request::new(());
                request.metadata_mut().insert("authorization",format!("Bearer {token}").parse()?);
                assert!(auth.verify_human_subject(&request).await.is_err());
                assert!(auth.verify_subject(&request).await.is_err());
            }
            Ok(())
        })
    }
}
