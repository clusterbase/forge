use std::{
    error::Error,
    io,
    path::Path,
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use tokio::{
    sync::{Semaphore, SemaphorePermit},
    task::JoinHandle,
};
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

type HarnessResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;
type ConnectionTask = JoinHandle<Result<(), tokio_postgres::Error>>;

static NEXT_PROJECT: AtomicU64 = AtomicU64::new(1);
static DATABASE_SLOTS: Semaphore = Semaphore::const_new(2);
const DATABASE_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DATABASE_CONNECT_RETRY_DELAY: Duration = Duration::from_millis(50);
const TEST_OWNER_ID: Uuid = Uuid::from_u128(0x9000_0000_0000_0000_0000_0000_0000_0001);

pub(crate) async fn insert_test_repository(
    client: &Client,
    repository_id: Uuid,
) -> Result<(), tokio_postgres::Error> {
    client
        .execute(
            "INSERT INTO actors (id, kind, handle) VALUES ($1, 'service', 'test-owner') \
             ON CONFLICT (id) DO NOTHING",
            &[&TEST_OWNER_ID],
        )
        .await?;
    let name = format!("repository-{repository_id}");
    client
        .execute(
            "INSERT INTO repositories (id, object_format, owner_actor_id, name) \
             VALUES ($1, 'sha1', $2, $3)",
            &[&repository_id, &TEST_OWNER_ID, &name],
        )
        .await?;
    Ok(())
}

pub(crate) async fn assert_accepted_audit_event(client: &Client, operation: &str) -> HarnessResult {
    let count: i64 = client
        .query_one(
            "SELECT COUNT(*) FROM repository_audit_events \
             WHERE operation = $1 AND outcome = 'accepted'",
            &[&operation],
        )
        .await?
        .try_get(0)?;
    if count == 0 {
        return Err(
            io::Error::other(format!("no accepted {operation} audit event was recorded")).into(),
        );
    }
    Ok(())
}

pub(crate) async fn assert_rejected_audit_event(
    client: &Client,
    operation: &str,
    reason: &str,
) -> HarnessResult {
    let count: i64 = client
        .query_one(
            "SELECT COUNT(*) FROM repository_audit_events \
             WHERE operation = $1 AND outcome = 'rejected' AND reason = $2",
            &[&operation, &reason],
        )
        .await?
        .try_get(0)?;
    if count == 0 {
        return Err(io::Error::other(format!(
            "no rejected {operation} audit event recorded reason {reason}"
        ))
        .into());
    }
    Ok(())
}

pub(crate) struct TestDatabase {
    client: Option<Client>,
    connection: Option<ConnectionTask>,
    additional_connections: Vec<ConnectionTask>,
    connection_url: String,
    project: ComposeProject,
    _slot: SemaphorePermit<'static>,
}

impl TestDatabase {
    pub(crate) async fn start(migrations: &[&str]) -> HarnessResult<Self> {
        let slot = DATABASE_SLOTS
            .acquire()
            .await
            .map_err(|error| io::Error::other(format!("database test slots closed: {error}")))?;
        let sequence = NEXT_PROJECT.fetch_add(1, Ordering::Relaxed);
        let name = format!("forge-postgres-{}-{sequence}", std::process::id());
        let mut project = ComposeProject::new(name);
        if let Err(error) = run_compose(
            project.name(),
            ["up", "--detach", "--wait", "--wait-timeout", "60"],
        ) {
            return Err(project.cleanup_after(error.into()));
        }

        let started = connect_and_migrate(project.name(), migrations).await;
        match started {
            Ok((client, connection, connection_url)) => Ok(Self {
                client: Some(client),
                connection: Some(connection),
                additional_connections: Vec::new(),
                connection_url,
                project,
                _slot: slot,
            }),
            Err(error) => Err(project.cleanup_after(error)),
        }
    }

    pub(crate) fn client(&self) -> HarnessResult<&Client> {
        self.client
            .as_ref()
            .ok_or_else(|| io::Error::other("test database is closed").into())
    }

    pub(crate) fn client_mut(&mut self) -> HarnessResult<&mut Client> {
        self.client
            .as_mut()
            .ok_or_else(|| io::Error::other("test database is closed").into())
    }

    pub(crate) async fn additional_client(&mut self) -> HarnessResult<Client> {
        let (client, connection) = tokio_postgres::connect(&self.connection_url, NoTls).await?;
        self.additional_connections.push(tokio::spawn(connection));
        Ok(client)
    }

    pub(crate) fn project(&self) -> &str {
        self.project.name()
    }

    pub(crate) fn project_exists(project: &str) -> HarnessResult<bool> {
        let output = run_compose(project, ["ps", "--quiet", "--all"])?;
        Ok(!output.stdout.is_empty())
    }

    pub(crate) async fn close(mut self) -> HarnessResult {
        drop(self.client.take());
        let mut connections = self.additional_connections.drain(..).collect::<Vec<_>>();
        if let Some(connection) = self.connection.take() {
            connections.push(connection);
        }
        let connection_result = close_connections(connections).await;
        match connection_result {
            Ok(()) => self.project.remove().map_err(Into::into),
            Err(error) => Err(self.project.cleanup_after(error)),
        }
    }
}

struct ComposeProject {
    name: String,
    removed: bool,
}

impl ComposeProject {
    const fn new(name: String) -> Self {
        Self {
            name,
            removed: false,
        }
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn remove(&mut self) -> io::Result<()> {
        run_compose(&self.name, ["down", "--volumes", "--remove-orphans"])?;
        self.removed = true;
        Ok(())
    }

    fn cleanup_after(
        &mut self,
        primary: Box<dyn Error + Send + Sync>,
    ) -> Box<dyn Error + Send + Sync> {
        match self.remove() {
            Ok(()) => primary,
            Err(cleanup) => io::Error::other(format!(
                "{primary}; Docker Compose cleanup also failed: {cleanup}"
            ))
            .into(),
        }
    }
}

impl Drop for ComposeProject {
    fn drop(&mut self) {
        if !self.removed {
            let _cleanup = self.remove();
        }
    }
}

async fn close_connections(connections: Vec<ConnectionTask>) -> HarnessResult {
    for connection in connections {
        tokio::time::timeout(Duration::from_secs(5), connection).await???;
    }
    Ok(())
}

async fn connect_and_migrate(
    project: &str,
    migrations: &[&str],
) -> HarnessResult<(Client, ConnectionTask, String)> {
    let port = run_compose(project, ["port", "postgres", "5432"])?;
    let address = String::from_utf8(port.stdout)?;
    let port = address
        .trim()
        .rsplit_once(':')
        .map(|(_, port)| port)
        .ok_or_else(|| io::Error::other(format!("unexpected Docker port output: {address:?}")))?;
    let connection_url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");
    let (client, connection) = connect_when_ready(&connection_url).await?;
    let connection = tokio::spawn(connection);
    for migration in migrations {
        client.batch_execute(migration).await?;
    }
    Ok((client, connection, connection_url))
}

async fn connect_when_ready(
    connection_url: &str,
) -> HarnessResult<(
    Client,
    tokio_postgres::Connection<tokio_postgres::Socket, tokio_postgres::tls::NoTlsStream>,
)> {
    let deadline = tokio::time::Instant::now() + DATABASE_CONNECT_TIMEOUT;
    loop {
        match tokio_postgres::connect(connection_url, NoTls).await {
            Ok(connected) => return Ok(connected),
            Err(_) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(DATABASE_CONNECT_RETRY_DELAY).await;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn run_compose<const N: usize>(project: &str, args: [&str; N]) -> io::Result<Output> {
    let crates_directory = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or_else(|| io::Error::other("crate manifest has no parent directory"))?;
    let compose_file = crates_directory.join("forge-postgres/tests/docker-compose.yaml");
    let output = Command::new("docker")
        .args(["compose", "--file"])
        .arg(compose_file)
        .args(["--project-name", project])
        .args(args)
        .output()?;

    if output.status.success() {
        Ok(output)
    } else {
        Err(io::Error::other(format!(
            "Docker Compose failed with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}
