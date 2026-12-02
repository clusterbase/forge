//! Forge's API and Git protocol server.

use jsonwebtoken as _;
use reqwest as _;
use serde as _;
use std::{error::Error, fmt, sync::Arc};
#[cfg(test)]
use wiremock as _;

use axum as _;
use base64 as _;
use forge_core::{ActorHandle, GitObjectId, GitObjectKind, GitRefName};
use forge_git as _;
use forge_objects::{GitObject, ImmutableObjectStore, SegmentError};
use forge_postgres::migrate;
use forge_protocol as _;
use forge_server::access_token::{AccessTokenVerifier, AuthError};
use futures_util as _;
use getrandom as _;
use hmac as _;
#[cfg(test)]
use http_body_util as _;
#[cfg(test)]
use hyper as _;
#[cfg(test)]
use hyper_util as _;
use moka as _;
use prometheus_client as _;
use prost as _;
use serde_json as _;
use sha2::{Digest, Sha256};
use tempfile as _;
use thiserror as _;
use tokio::{
    net::TcpListener,
    sync::oneshot,
    task::JoinHandle,
    time::{Instant, Interval},
};
use tokio_postgres::{Client, NoTls};
use tonic as _;
use tonic_web as _;
use tracing as _;
use tracing_subscriber as _;
use url as _;
use uuid::Uuid;

const PUBLICATION_MAINTENANCE_PERIOD: std::time::Duration = std::time::Duration::from_secs(30);
type AppError = Box<dyn Error + Send + Sync>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Command {
    Serve,
    VerifyStaging,
}

#[derive(Debug)]
struct CommandError(String);

impl fmt::Display for CommandError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown Forge server command: {}", self.0)
    }
}

impl Error for CommandError {}

fn parse_command(args: impl IntoIterator<Item = String>) -> Result<Command, CommandError> {
    let mut args = args.into_iter();
    let command = match args.next().as_deref() {
        None | Some("serve") => Command::Serve,
        Some("verify-staging") => Command::VerifyStaging,
        Some(other) => return Err(CommandError(other.to_owned())),
    };
    if args.next().is_some() {
        return Err(CommandError("multiple arguments".to_owned()));
    }
    Ok(command)
}

fn staging_git_graph() -> Result<Vec<GitObject>, SegmentError> {
    let blob = GitObject::new(
        GitObjectKind::Blob,
        b"Forge staging durable-source proof\n".to_vec(),
    )?;
    let mut tree_body = b"100644 PROOF.txt\0".to_vec();
    tree_body.extend_from_slice(blob.id().as_bytes());
    let tree = GitObject::new(GitObjectKind::Tree, tree_body)?;
    let commit_body = format!(
        "tree {}\nauthor Forge <forge@example.com> 0 +0000\ncommitter Forge <forge@example.com> 0 +0000\n\nstaging durable-source proof\n",
        tree.id(),
    )
    .into_bytes();
    let commit = GitObject::new(GitObjectKind::Commit, commit_body)?;
    Ok(vec![blob, tree, commit])
}

fn main() -> Result<(), AppError> {
    let command = parse_command(std::env::args().skip(1))?;
    let config = forge_server::RuntimeConfig::from_environment()?;
    let telemetry = forge_server::Telemetry::install()?;
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async move {
            match command {
                Command::Serve => run(config, telemetry).await,
                Command::VerifyStaging => verify_staging(config).await,
            }
        })
}

struct RuntimeDependencies {
    client: Client,
    publication_client: Client,
    authority: ImmutableObjectStore,
    connection_tasks: ConnectionTasks,
}

struct ConnectionTasks {
    read: ConnectionTask,
    publication: ConnectionTask,
}

impl ConnectionTasks {
    async fn failure(&mut self) -> AppError {
        tokio::select! {
            failure = self.read.failure() => failure,
            failure = self.publication.failure() => failure,
        }
    }
}

struct ConnectionTask(JoinHandle<Result<(), tokio_postgres::Error>>);

impl ConnectionTask {
    async fn failure(&mut self) -> AppError {
        match (&mut self.0).await {
            Ok(Ok(())) => {
                std::io::Error::other("PostgreSQL connection driver terminated unexpectedly").into()
            }
            Ok(Err(error)) => error.into(),
            Err(error) => error.into(),
        }
    }
}

impl Drop for ConnectionTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn connect_dependencies(
    config: &forge_server::RuntimeConfig,
) -> Result<RuntimeDependencies, AppError> {
    let (mut client, connection) = config.postgres_config().connect(NoTls).await?;
    let read_connection_task = ConnectionTask(tokio::spawn(connection));
    migrate(&mut client).await?;
    let (publication_client, publication_connection) =
        config.postgres_config().connect(NoTls).await?;
    let publication_connection_task = ConnectionTask(tokio::spawn(publication_connection));
    let authority = ImmutableObjectStore::new(config.object_store_config())?;
    Ok(RuntimeDependencies {
        client,
        publication_client,
        authority,
        connection_tasks: ConnectionTasks {
            read: read_connection_task,
            publication: publication_connection_task,
        },
    })
}

fn object_reader(
    config: &forge_server::RuntimeConfig,
) -> std::io::Result<forge_server::ObjectReader> {
    std::fs::create_dir_all(config.cache_directory())?;
    forge_server::ObjectReader::new(
        config.cache_directory(),
        config.ram_cache_bytes(),
        config.nvme_cache_bytes(),
    )
}

fn control_authenticator(
    config: &forge_server::RuntimeConfig,
) -> Result<forge_server::ControlAuthenticator, AppError> {
    let verifier = hydra_verifier(config)?;
    let warm_verifier = verifier.clone();
    tokio::spawn(async move {
        if let Err(error) = warm_verifier.refresh().await {
            tracing::warn!(%error, "Hydra JWKS warm-up failed; requests will retry lazily");
        }
    });
    let mut control_authenticator = forge_server::ControlAuthenticator::new(verifier);
    if let Some(endpoint) = config.infra_identity_url() {
        control_authenticator =
            control_authenticator.with_vm_identity(endpoint, config.infra_ca_cert())?;
    }
    match (
        std::env::var("FORGE_MEMBERSHIP_URL"),
        std::env::var("FORGE_MEMBERSHIP_TOKEN"),
    ) {
        (Ok(url), Ok(token)) => {
            control_authenticator =
                control_authenticator.with_membership(&url, token, config.infra_ca_cert())?;
        }
        (Err(std::env::VarError::NotPresent), Err(std::env::VarError::NotPresent)) => {}
        _ => return Err("both membership endpoint and token must be configured".into()),
    }
    Ok(control_authenticator)
}

async fn run(
    config: forge_server::RuntimeConfig,
    telemetry: forge_server::Telemetry,
) -> Result<(), AppError> {
    let RuntimeDependencies {
        client,
        publication_client,
        authority,
        mut connection_tasks,
    } = connect_dependencies(&config).await?;
    forge_server::maintain_publications(&client).await?;
    let database = Arc::new(client);
    let authority = Arc::new(authority);
    let reader = Arc::new(object_reader(&config)?);
    let control_authenticator = control_authenticator(&config)?;
    let http_listener = TcpListener::bind(config.http_listen_address()).await?;
    let grpc_listener = TcpListener::bind(config.grpc_listen_address()).await?;
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let mut shutdown_tx = Some(shutdown_tx);
    let mut server = Box::pin(forge_server::serve_protocols(
        http_listener,
        grpc_listener,
        async move {
            drop(shutdown_rx.await);
        },
        forge_server::ServerDependencies::new(
            telemetry,
            forge_server::ServerDatabases::new(Arc::clone(&database), publication_client),
            authority,
            reader,
            control_authenticator,
            config.history_cursor_key(),
        )
        .with_web_app(forge_server::WebApp::new(
            config.web_directory(),
            config.hydra_issuer(),
            config.web_oauth_client_id(),
        )),
    ));
    let mut maintenance = maintenance_schedule(PUBLICATION_MAINTENANCE_PERIOD);

    loop {
        tokio::select! {
            result = &mut server => {
                result?;
                return Ok(());
            }
            failure = connection_tasks.failure() => {
                if let Some(shutdown_tx) = shutdown_tx.take() {
                    let _shutdown_result = shutdown_tx.send(());
                }
                server.await?;
                return Err(failure);
            }
            _ = maintenance.tick() => {
                forge_server::maintain_publications(&database).await?;
            }
            result = shutdown_signal() => {
                result?;
                if let Some(shutdown_tx) = shutdown_tx.take() {
                    let _shutdown_result = shutdown_tx.send(());
                }
                server.await?;
                return Ok(());
            }
        }
    }
}

fn hydra_verifier(config: &forge_server::RuntimeConfig) -> Result<AccessTokenVerifier, AuthError> {
    AccessTokenVerifier::new(
        config.hydra_issuer(),
        config.hydra_audience(),
        config.hydra_jwks_url(),
    )
}

fn maintenance_schedule(period: std::time::Duration) -> Interval {
    tokio::time::interval_at(Instant::now() + period, period)
}

fn staging_identities(source_revision: &str) -> (Uuid, Uuid, Uuid) {
    let identity = |kind: &[u8]| {
        let mut hasher = Sha256::new();
        hasher.update(b"forge-staging-proof\0");
        hasher.update(kind);
        hasher.update(b"\0");
        hasher.update(source_revision.as_bytes());
        let digest = hasher.finalize();
        let mut bytes = [0_u8; 16];
        bytes.copy_from_slice(&digest[..16]);
        Uuid::from_bytes(bytes)
    };
    (
        identity(b"repository"),
        identity(b"attempt"),
        identity(b"segment"),
    )
}

const fn staging_access_actor_id() -> Uuid {
    Uuid::from_u128(0x5000_0000_0000_0000_0000_0000_0000_0501)
}

fn validate_staging_hydra_subject(subject: &str) -> Result<(), AppError> {
    if subject.is_empty() || subject.len() > 255 {
        return Err(std::io::Error::other(
            "FORGE_STAGING_HYDRA_SUBJECT must contain 1 to 255 bytes",
        )
        .into());
    }
    Ok(())
}

async fn seed_staging_access(
    client: &mut Client,
    repository_id: Uuid,
    hydra_subject: &str,
) -> Result<(Uuid, ActorHandle), AppError> {
    let transaction = client.transaction().await?;
    let existing = transaction
        .query_opt(
            "SELECT actor.id, actor.handle FROM hydra_identities AS identity \
             JOIN actors AS actor ON actor.id = identity.actor_id WHERE identity.subject = $1",
            &[&hydra_subject],
        )
        .await?;
    let (actor_id, handle) = if let Some(existing) = existing {
        (
            existing.try_get(0)?,
            ActorHandle::new(existing.try_get(1)?)?,
        )
    } else {
        let actor_id = staging_access_actor_id();
        let handle = ActorHandle::new("staging-proof".to_owned())?;
        transaction
            .execute(
                "INSERT INTO actors (id, kind, handle) VALUES ($1, 'human', $2) \
                 ON CONFLICT (id) DO NOTHING",
                &[&actor_id, &handle.as_str()],
            )
            .await?;
        transaction
            .execute(
                "INSERT INTO hydra_identities (subject, actor_id) VALUES ($1, $2)",
                &[&hydra_subject, &actor_id],
            )
            .await?;
        (actor_id, handle)
    };
    let repository_name = format!("repository-{repository_id}");
    transaction
        .execute(
            "INSERT INTO repositories (id, object_format, owner_actor_id, name) \
             VALUES ($1, 'sha1', $2, $3) ON CONFLICT (id) DO NOTHING",
            &[&repository_id, &actor_id, &repository_name],
        )
        .await?;
    transaction
        .execute(
            "INSERT INTO repository_permissions (repository_id, actor_id, permission) \
             VALUES ($1, $2, 'write') \
             ON CONFLICT (repository_id, actor_id) DO UPDATE SET permission = 'write'",
            &[&repository_id, &actor_id],
        )
        .await?;
    transaction.commit().await?;
    Ok((actor_id, handle))
}

async fn verify_staging(config: forge_server::RuntimeConfig) -> Result<(), AppError> {
    let mut dependencies = connect_dependencies(&config).await?;
    let (repository_id, attempt_id, segment_id) = staging_identities(config.source_revision());
    let hydra_subject = std::env::var("FORGE_STAGING_HYDRA_SUBJECT")?;
    validate_staging_hydra_subject(&hydra_subject)?;
    let (actor_id, owner) =
        seed_staging_access(&mut dependencies.client, repository_id, &hydra_subject).await?;
    let objects = staging_git_graph()?;
    let root = *objects
        .last()
        .ok_or_else(|| std::io::Error::other("staging Git graph is empty"))?
        .id();
    let receipt = forge_server::PublicationCoordinator::new(&dependencies.authority)
        .publish(
            &mut dependencies.client,
            forge_server::PublishObjects {
                repository_id,
                attempt_id,
                receipt_actor_id: Some(actor_id),
                segment_id,
                updates: vec![forge_server::PublishRefUpdate {
                    ref_name: GitRefName::new("refs/heads/main".to_owned())?,
                    expected_object_id: None,
                    new_object_id: Some(root),
                }],
                objects,
            },
        )
        .await?;

    verify_staging_reads(&config, &dependencies, repository_id).await?;
    verify_staging_reads(&config, &dependencies, repository_id).await?;
    tracing::info!(
        repository_id = %repository_id,
        receipt_id = %attempt_id,
        owner = owner.as_str(),
        generation = receipt.generation(),
        "staging durable-source proof completed"
    );
    Ok(())
}

async fn verify_staging_reads(
    config: &forge_server::RuntimeConfig,
    dependencies: &RuntimeDependencies,
    repository_id: Uuid,
) -> Result<(), AppError> {
    let reader = object_reader(config)?;
    for object in staging_git_graph()? {
        let bytes = reader
            .read_published(
                &dependencies.client,
                &dependencies.authority,
                repository_id,
                *object.id(),
            )
            .await?;
        assert_object_bytes(*object.id(), object.data(), &bytes)?;
    }
    Ok(())
}

fn assert_object_bytes(
    object_id: GitObjectId,
    expected: &[u8],
    actual: &Arc<[u8]>,
) -> Result<(), AppError> {
    if actual.as_ref() != expected {
        return Err(std::io::Error::other(format!(
            "published staging object {object_id} returned different bytes"
        ))
        .into());
    }
    Ok(())
}

#[cfg(unix)]
async fn shutdown_signal() -> std::io::Result<()> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

    tokio::select! {
        result = tokio::signal::ctrl_c() => result,
        _ = terminate.recv() => Ok(()),
    }
}

#[cfg(not(unix))]
async fn shutdown_signal() -> std::io::Result<()> {
    tokio::signal::ctrl_c().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_defaults_to_serve_and_rejects_extra_arguments() -> Result<(), CommandError> {
        assert_eq!(parse_command(Vec::new())?, Command::Serve);
        assert_eq!(
            parse_command(vec!["verify-staging".to_owned()])?,
            Command::VerifyStaging
        );
        assert!(parse_command(vec!["serve".to_owned(), "extra".to_owned()]).is_err());
        Ok::<_, CommandError>(())
    }

    #[test]
    fn staging_proof_uses_a_real_blob_tree_commit_graph() -> Result<(), SegmentError> {
        let objects = staging_git_graph()?;
        assert_eq!(objects.len(), 3);
        assert_eq!(objects[0].kind(), GitObjectKind::Blob);
        assert_eq!(objects[1].kind(), GitObjectKind::Tree);
        assert_eq!(objects[2].kind(), GitObjectKind::Commit);
        assert_eq!(objects[1].references()[0].id(), *objects[0].id());
        assert_eq!(objects[2].references()[0].id(), *objects[1].id());
        Ok(())
    }

    #[test]
    fn staging_proof_identity_is_stable_within_one_revision_and_changes_between_revisions() {
        let first = staging_identities("01cd4cff2858");

        assert_eq!(first, staging_identities("01cd4cff2858"));
        assert_ne!(first, staging_identities("68d2eaf4062f"));
        let actor_id = staging_access_actor_id();
        assert_eq!(
            actor_id,
            Uuid::from_u128(0x5000_0000_0000_0000_0000_0000_0000_0501)
        );
    }

    #[test]
    fn staging_hydra_subject_is_bounded() -> Result<(), AppError> {
        validate_staging_hydra_subject("user-1")?;
        assert!(validate_staging_hydra_subject("").is_err());
        assert!(validate_staging_hydra_subject(&"x".repeat(256)).is_err());
        Ok(())
    }

    #[test]
    fn completed_database_driver_is_a_server_failure() -> Result<(), AppError> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let mut task =
                    ConnectionTask(tokio::spawn(async { Ok::<(), tokio_postgres::Error>(()) }));

                let error = task.failure().await;

                assert!(error.to_string().contains("terminated"));
                Ok(())
            })
    }

    #[test]
    fn publication_maintenance_schedule_recurs_after_startup() -> Result<(), AppError> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let mut schedule = maintenance_schedule(std::time::Duration::from_millis(1));

                tokio::time::timeout(std::time::Duration::from_millis(50), schedule.tick()).await?;
                tokio::time::timeout(std::time::Duration::from_millis(50), schedule.tick()).await?;
                Ok(())
            })
    }
}
