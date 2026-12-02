use crate::ControlAuthenticator;
use forge_core::{ActorHandle, RepositoryName};
use forge_postgres::find_repository_by_owner_name;
use tokio::sync::Mutex;
use tokio_postgres::Client;
use tonic::{Request, Status};
use uuid::Uuid;

pub(super) struct NamedAccess {
    pub(super) repository_id: Uuid,
    pub(super) individual: Uuid,
    pub(super) grant: Uuid,
    pub(super) owner: ActorHandle,
    pub(super) name: RepositoryName,
    pub(super) expiry: u64,
}

impl ControlAuthenticator {
    pub(super) async fn authorize_named<T: Sync>(
        &self,
        auth_database: &Client,
        command_database: &Mutex<Client>,
        request: &Request<T>,
        owner: &str,
        name: &str,
    ) -> Result<NamedAccess, Status> {
        let (subject, scope, expiry) = self.repository_identity(request).await?;
        let owner = ActorHandle::new(owner.to_owned())
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let name = RepositoryName::new(name.to_owned())
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let repository = find_repository_by_owner_name(auth_database, &owner, &name)
            .await
            .map_err(|_| Status::internal("repository lookup failed"))?
            .ok_or_else(crate::organization_access::hidden)?;
        let org = forge_postgres::repository_organization(auth_database, repository)
            .await
            .map_err(|_| Status::internal("repository ownership lookup failed"))?;
        let (actor, grant) = if let Some((org, namespace)) = org {
            self.membership
                .as_ref()
                .ok_or_else(crate::organization_access::unavailable)?
                .check(&subject, org, scope)
                .await?;
            let mut db = command_database.lock().await;
            (
                forge_postgres::ensure_publish_actor(&mut db, &subject)
                    .await
                    .map_err(|_| Status::internal("Forge account provisioning failed"))?,
                Some(namespace),
            )
        } else {
            (
                forge_postgres::find_hydra_actor(auth_database, &subject)
                    .await
                    .map_err(|_| Status::internal("actor lookup failed"))?
                    .ok_or_else(crate::organization_access::hidden)?,
                None,
            )
        };
        Ok(NamedAccess {
            repository_id: repository,
            individual: actor,
            grant: grant.unwrap_or(actor),
            owner,
            name,
            expiry,
        })
    }
}
