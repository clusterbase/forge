use std::path::Path;
use tonic::Status;
use uuid::Uuid;

#[derive(Clone)]
pub(super) struct Membership {
    client: reqwest::Client,
    endpoint: url::Url,
    token: String,
}

impl Membership {
    pub(super) fn new(
        endpoint: &str,
        token: String,
        ca: Option<&Path>,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        if token.trim().is_empty() {
            return Err("empty organization directory credential".into());
        }
        let (client, endpoint) = crate::vm_identity::trusted_endpoint(endpoint, ca, true)?;
        Ok(Self {
            client,
            endpoint,
            token,
        })
    }

    pub(super) async fn organizations(
        &self,
        subject: &str,
        scope: Option<Uuid>,
    ) -> Result<Vec<Uuid>, Status> {
        if let Some(org) = scope {
            self.check(subject, org, scope).await?;
            return Ok(vec![org]);
        }
        let mut response = self
            .client
            .post(self.endpoint.clone())
            .bearer_auth(&self.token)
            .json(&serde_json::json!({"subject":subject}))
            .send()
            .await
            .map_err(|_| unavailable())?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(unavailable());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| unavailable())? {
            if bytes.len().saturating_add(chunk.len()) > 1_048_576 {
                return Err(unavailable());
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice::<Vec<String>>(&bytes)
            .map_err(|_| unavailable())?
            .into_iter()
            .map(|raw| Uuid::parse_str(&raw).map_err(|_| unavailable()))
            .collect()
    }

    pub(super) async fn check(
        &self,
        subject: &str,
        organization: Uuid,
        vm_scope: Option<Uuid>,
    ) -> Result<(), Status> {
        if vm_scope.is_some_and(|scope| scope != organization) {
            return Err(hidden());
        }
        let response = self
            .client
            .post(self.endpoint.clone())
            .bearer_auth(&self.token)
            .json(
                &serde_json::json!({"subject":subject,"organization_id":organization.to_string()}),
            )
            .send()
            .await
            .map_err(|_| unavailable())?;
        match response.status().as_u16() {
            204 => Ok(()),
            403 | 404 => Err(hidden()),
            _ => Err(unavailable()),
        }
    }
}
pub(super) fn hidden() -> Status {
    Status::not_found("repository was not found")
}
pub(super) fn unavailable() -> Status {
    Status::unavailable("organization directory unavailable")
}

pub(super) async fn git_actor(
    db: &tokio_postgres::Client,
    membership: Option<&Membership>,
    repository: Uuid,
    digest: [u8; 32],
    permission: forge_core::RepositoryPermission,
) -> Result<Uuid, axum::response::Response> {
    use axum::{http::StatusCode, response::IntoResponse as _};
    let server_error = |_| StatusCode::INTERNAL_SERVER_ERROR.into_response();
    if let Some((organization, _)) = forge_postgres::repository_organization(db, repository)
        .await
        .map_err(server_error)?
    {
        let (subject, actor) = forge_postgres::organization_git_actor(db, repository, digest)
            .await
            .map_err(server_error)?
            .ok_or_else(crate::git_auth::unauthorized)?;
        let directory =
            membership.ok_or_else(|| StatusCode::SERVICE_UNAVAILABLE.into_response())?;
        directory
            .check(&subject, organization, None)
            .await
            .map_err(|status| match status.code() {
                tonic::Code::NotFound => crate::git_auth::unauthorized(),
                _ => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            })?;
        return Ok(actor);
    }
    forge_postgres::authorize_repository(db, repository, digest, permission)
        .await
        .map_err(server_error)?
        .map(forge_postgres::RepositoryAuthorization::actor_id)
        .ok_or_else(crate::git_auth::unauthorized)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, http::StatusCode, routing::post};
    use forge_core::{GitRefName, RepositoryName, RepositoryPermission};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
    #[test]
    fn issued_git_credential_rechecks_the_individual_member_on_each_fetch_and_push() -> TestResult {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?
            .block_on(check_revocation())
    }

    const fn membership_status(permitted: bool) -> StatusCode {
        if permitted {
            StatusCode::NO_CONTENT
        } else {
            StatusCode::FORBIDDEN
        }
    }

    fn directory_reply(
        request: &serde_json::Value,
        org: Uuid,
        member: bool,
        authenticated: bool,
    ) -> axum::response::Response {
        use axum::response::IntoResponse as _;
        if !authenticated {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        if request.get("organization_id").is_none() {
            let ids: Vec<_> = member.then(|| org.to_string()).into_iter().collect();
            return serde_json::json!(ids).to_string().into_response();
        }
        membership_status(member && request["organization_id"] == org.to_string()).into_response()
    }

    async fn can_discover(
        db: &tokio_postgres::Client,
        directory: &Membership,
        subject: &str,
        repo: Uuid,
    ) -> TestResult<bool> {
        let organizations = directory.organizations(subject, None).await?;
        let actor = forge_postgres::find_hydra_actor(db, subject).await?;
        let page = forge_postgres::list_member_repositories(
            db,
            actor,
            &organizations,
            None,
            std::num::NonZeroU32::MIN,
        )
        .await?;
        Ok(page
            .repositories()
            .iter()
            .any(|r| r.repository_id() == repo))
    }

    async fn directory(
        org: Uuid,
        membership: Arc<AtomicBool>,
    ) -> TestResult<(Membership, tokio::task::JoinHandle<std::io::Result<()>>)> {
        let app = Router::new().route(
            "/membership",
            post(
                move |headers: axum::http::HeaderMap, body: axum::body::Bytes| {
                    let request: serde_json::Value =
                        serde_json::from_slice(&body).unwrap_or_default();
                    let member = request["subject"] == "publisher"
                        || (membership.load(Ordering::SeqCst) && request["subject"] == "editor");
                    let authenticated = headers
                        .get("authorization")
                        .is_some_and(|h| h == "Bearer test-key");
                    let reply = directory_reply(&request, org, member, authenticated);
                    async move { reply }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = url::Url::parse(&format!("http://{}/membership", listener.local_addr()?))?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let check = Membership {
            client: reqwest::Client::new(),
            endpoint,
            token: "test-key".to_owned(),
        };
        Ok((check, server))
    }

    async fn check_revocation() -> TestResult {
        let mut database = crate::support::TestDatabase::start(&[]).await?;
        let db = database.client_mut()?;
        forge_postgres::migrate(db).await?;
        let org = Uuid::new_v4();
        let owner = forge_postgres::ensure_organization_namespace(db, org).await?;
        let creator = forge_postgres::ensure_publish_actor(db, "publisher").await?;
        let member = forge_postgres::ensure_publish_actor(db, "editor").await?;
        let key = Uuid::new_v4();
        let name = RepositoryName::new("site".to_owned())?;
        let branch = GitRefName::new("refs/heads/main".to_owned())?;
        let repo = forge_postgres::create_owned_repository(db, creator, owner, key, &name, &branch)
            .await?;
        let id = repo.repository_id();
        assert_eq!(
            forge_postgres::repository_organization(db, id).await?,
            Some((org, owner))
        );
        assert!(matches!(
            forge_postgres::create_repository(db, creator, key, &name, &branch).await,
            Err(forge_postgres::CreateRepositoryError::IdempotencyConflict)
        ));
        let digest = [3; 32];
        assert!(
            forge_postgres::issue_git_credential(db, member, id, digest, 4_000_000_000)
                .await?
                .is_none()
        );
        assert!(
            forge_postgres::issue_scoped_git_credential(
                db,
                member,
                owner,
                id,
                digest,
                4_000_000_000
            )
            .await?
            .is_some()
        );
        let active = Arc::new(AtomicBool::new(true));
        let (check, server) = directory(org, Arc::clone(&active)).await?;
        assert!(
            check
                .check("editor", org, Some(Uuid::new_v4()))
                .await
                .is_err()
        );
        assert!(can_discover(db, &check, "publisher", id).await?);
        assert!(can_discover(db, &check, "editor", id).await?);
        for permission in [RepositoryPermission::Read, RepositoryPermission::Write] {
            assert_eq!(
                git_actor(db, Some(&check), id, digest, permission)
                    .await
                    .ok(),
                Some(member)
            );
        }
        active.store(false, Ordering::SeqCst);
        assert!(!can_discover(db, &check, "editor", id).await?);
        assert!(can_discover(db, &check, "publisher", id).await?);
        for permission in [RepositoryPermission::Read, RepositoryPermission::Write] {
            assert_eq!(
                git_actor(db, Some(&check), id, digest, permission)
                    .await
                    .err()
                    .map(|r| r.status()),
                Some(StatusCode::UNAUTHORIZED)
            );
        }
        server.abort();
        database.close().await
    }
    #[test]
    fn real_git_team_member_can_publish_then_loses_access_with_the_same_token() -> TestResult {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?
            .block_on(real_git())
    }

    fn git(path: &std::path::Path, user: &str, args: &[&str]) -> TestResult<std::process::Output> {
        use base64::Engine as _;
        let header = base64::engine::general_purpose::STANDARD.encode(format!("forge:{user}"));
        Ok(std::process::Command::new("git")
            .current_dir(path)
            .env("GIT_TERMINAL_PROMPT", "0")
            .args([
                "-c",
                "protocol.version=0",
                "-c",
                "credential.helper=",
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                &format!("http.extraHeader=Authorization: Basic {header}"),
            ])
            .args(args)
            .output()?)
    }

    fn assert_git_ok(output: &std::process::Output) {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn exercise_git(remote: &str, active: &AtomicBool) -> TestResult {
        let original = tempfile::tempdir()?;
        let checkout = tempfile::tempdir()?;
        assert_git_ok(&git(original.path(), "publisher", &["init", "-b", "main"])?);
        assert_git_ok(&git(
            original.path(),
            "publisher",
            &["commit", "--allow-empty", "-m", "first"],
        )?);
        assert_git_ok(&git(
            original.path(),
            "publisher",
            &["push", remote, "main"],
        )?);
        assert_git_ok(&git(checkout.path(), "editor", &["clone", remote, "."])?);
        std::fs::write(checkout.path().join("index.html"), "second member")?;
        assert_git_ok(&git(checkout.path(), "editor", &["add", "index.html"])?);
        assert_git_ok(&git(
            checkout.path(),
            "editor",
            &["commit", "-m", "second"],
        )?);
        assert_git_ok(&git(
            checkout.path(),
            "editor",
            &["push", "origin", "main"],
        )?);
        active.store(false, Ordering::SeqCst);
        assert!(
            !git(checkout.path(), "editor", &["fetch", "origin"])?
                .status
                .success()
        );
        assert!(
            !git(
                checkout.path(),
                "editor",
                &["push", "origin", "HEAD:removed"]
            )?
            .status
            .success()
        );
        assert_git_ok(&git(
            original.path(),
            "publisher",
            &["fetch", remote, "main"],
        )?);
        Ok(())
    }

    async fn real_git() -> TestResult {
        use sha2::{Digest as _, Sha256};
        let mut db = crate::support::TestDatabase::start(&[]).await?;
        forge_postgres::migrate(db.client_mut()?).await?;
        let org = Uuid::new_v4();
        let ns = forge_postgres::ensure_organization_namespace(db.client_mut()?, org).await?;
        let publisher = forge_postgres::ensure_publish_actor(db.client_mut()?, "publisher").await?;
        let repo = forge_postgres::create_owned_repository(
            db.client_mut()?,
            publisher,
            ns,
            Uuid::new_v4(),
            &RepositoryName::new("site".to_owned())?,
            &GitRefName::new("refs/heads/main".to_owned())?,
        )
        .await?;
        for user in ["publisher", "editor"] {
            let actor = forge_postgres::ensure_publish_actor(db.client_mut()?, user).await?;
            assert!(
                forge_postgres::issue_scoped_git_credential(
                    db.client_mut()?,
                    actor,
                    ns,
                    repo.repository_id(),
                    Sha256::digest(user.as_bytes()).into(),
                    4_000_000_000
                )
                .await?
                .is_some()
            );
        }
        let active = Arc::new(AtomicBool::new(true));
        let (membership, directory_server) = directory(org, Arc::clone(&active)).await?;
        let mut auth = crate::unused_control_authenticator()?;
        auth.membership = Some(membership);
        let tmp = tempfile::tempdir()?;
        let dependencies = crate::ServerDependencies::new(
            crate::Telemetry::isolated_for_test(),
            crate::ServerDatabases::new(
                Arc::new(db.additional_client().await?),
                db.additional_client().await?,
            ),
            Arc::new(crate::test_store::MemoryStore::default()),
            Arc::new(crate::ObjectReader::new(tmp.path(), 1024, 4096)?),
            auth,
            [4; 32],
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let remote = format!(
            "http://{}/{}/site.git",
            listener.local_addr()?,
            repo.owner().as_str()
        );
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(crate::serve_with_store(
            listener,
            async move {
                drop(stopped.await);
            },
            dependencies,
        ));
        exercise_git(&remote, &active)?;
        let _ = stop.send(());
        server.await??;
        directory_server.abort();
        db.close().await
    }
}
