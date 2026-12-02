use tokio_postgres::Client;
use uuid::Uuid;

/// Gets or creates the stable repository namespace for an organization.
///
/// # Errors
/// Returns database errors. Random public handles keep human-claimed names independent.
pub async fn ensure_organization_namespace(
    client: &mut Client,
    organization: Uuid,
) -> Result<Uuid, tokio_postgres::Error> {
    let tx = client.transaction().await?;
    tx.query_one(
        "SELECT pg_advisory_xact_lock(hashtextextended($1, 1))",
        &[&organization.to_string()],
    )
    .await?;
    if let Some(row) = tx
        .query_opt(
            "SELECT owner_actor_id FROM organization_namespaces WHERE organization_id=$1",
            &[&organization],
        )
        .await?
    {
        let owner = row.try_get(0)?;
        tx.commit().await?;
        return Ok(owner);
    }
    let owner = loop {
        let owner = Uuid::new_v4();
        let handle = format!("org-{}", owner.simple());
        if tx.execute("INSERT INTO actors(id,kind,handle) VALUES ($1,'service',$2) ON CONFLICT DO NOTHING", &[&owner,&handle]).await? == 1 {
            break owner;
        }
    };
    tx.execute(
        "INSERT INTO organization_namespaces(organization_id,owner_actor_id) VALUES ($1,$2)",
        &[&organization, &owner],
    )
    .await?;
    tx.commit().await?;
    Ok(owner)
}

/// Returns the organization and namespace actor owning a repository, if organization-owned.
///
/// # Errors
/// Returns the database error that prevented the lookup.
pub async fn repository_organization(
    client: &Client,
    repository: Uuid,
) -> Result<Option<(Uuid, Uuid)>, tokio_postgres::Error> {
    client.query_opt("SELECT n.organization_id,n.owner_actor_id FROM repositories r JOIN organization_namespaces n ON n.owner_actor_id=r.owner_actor_id WHERE r.id=$1", &[&repository]).await?
        .map(|row| Ok((row.try_get(0)?,row.try_get(1)?))).transpose()
}

/// Returns the subject and actor of a valid, repository-bound credential for live membership checking.
///
/// # Errors
/// Returns database errors.
pub async fn organization_git_actor(
    client: &Client,
    repository: Uuid,
    digest: [u8; 32],
) -> Result<Option<(String, Uuid)>, tokio_postgres::Error> {
    client.query_opt("SELECT i.subject,c.actor_id FROM credentials c JOIN hydra_identities i ON i.actor_id=c.actor_id WHERE c.repository_id=$1 AND c.token_digest=$2 AND c.revoked_at IS NULL AND c.expires_at>CURRENT_TIMESTAMP", &[&repository,&digest.as_slice()]).await?.map(|row|Ok((row.try_get(0)?,row.try_get(1)?))).transpose()
}
