use super::{
    ActorHandle, RepositoryApi, RepositoryName, Request, Status, Uuid,
    find_repository_by_owner_name,
};

pub(super) struct NamedAccess {
    pub(super) repository_id: Uuid,
    pub(super) individual: Uuid,
    pub(super) grant: Uuid,
    pub(super) owner: ActorHandle,
    pub(super) name: RepositoryName,
    pub(super) expiry: u64,
}

impl<S: Send + Sync> RepositoryApi<S> {
    pub(super) async fn authorize_named<T: Sync>(
        &self,
        request: &Request<T>,
        owner: &str,
        name: &str,
    ) -> Result<NamedAccess, Status> {
        let (subject, scope, expiry) = self.authenticator.repository_identity(request).await?;
        let owner = ActorHandle::new(owner.to_owned())
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let name = RepositoryName::new(name.to_owned())
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let repository = find_repository_by_owner_name(&self.auth_database, &owner, &name)
            .await
            .map_err(|_| Status::internal("repository lookup failed"))?
            .ok_or_else(crate::organization_access::hidden)?;
        let org = forge_postgres::repository_organization(&self.auth_database, repository)
            .await
            .map_err(|_| Status::internal("repository ownership lookup failed"))?;
        let (actor, grant) = if let Some((org, namespace)) = org {
            self.authenticator
                .membership
                .as_ref()
                .ok_or_else(crate::organization_access::unavailable)?
                .check(&subject, org, scope)
                .await?;
            let mut db = self.command_database.lock().await;
            (
                forge_postgres::ensure_publish_actor(&mut db, &subject)
                    .await
                    .map_err(|_| Status::internal("Forge account provisioning failed"))?,
                Some(namespace),
            )
        } else {
            (
                forge_postgres::find_hydra_actor(&self.auth_database, &subject)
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
