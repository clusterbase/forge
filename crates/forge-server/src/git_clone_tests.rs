use std::{error::Error, fs, process::Command, sync::Arc};

use forge_core::{GitObjectKind, GitRefName};
use forge_objects::GitObject;
use forge_postgres::migrate;
use sha2::{Digest, Sha256};
use tokio::{net::TcpListener, sync::oneshot};
use uuid::Uuid;

use super::{
    ObjectReader, PublishObjects, PublishRefUpdate, ServerDatabases, ServerDependencies, Telemetry,
    publication_workflow::publish_with_store, serve_with_store, test_store::MemoryStore,
};

use crate::support::TestDatabase;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

struct MultiRootGraph {
    objects: Vec<GitObject>,
    updates: Vec<PublishRefUpdate>,
    roots: Vec<forge_core::GitObjectId>,
}

struct RunningServer {
    address: std::net::SocketAddr,
    shutdown: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
    _cache: tempfile::TempDir,
}

impl RunningServer {
    async fn start(database: &mut TestDatabase, authority: Arc<MemoryStore>) -> TestResult<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let cache = tempfile::tempdir()?;
        let reader = Arc::new(ObjectReader::new(cache.path(), 1_024, 4_096)?);
        let reads = Arc::new(database.additional_client().await?);
        let publications = database.additional_client().await?;
        let (shutdown, shutdown_rx) = oneshot::channel();
        let task = tokio::spawn(serve_with_store(
            listener,
            async move {
                drop(shutdown_rx.await);
            },
            ServerDependencies::new(
                Telemetry::isolated_for_test(),
                ServerDatabases::new(reads, publications),
                authority,
                reader,
                super::unused_control_authenticator()?,
                [7; 32],
            ),
        ));
        Ok(Self {
            address,
            shutdown,
            task,
            _cache: cache,
        })
    }

    async fn stop(self) -> TestResult {
        let _shutdown_result = self.shutdown.send(());
        self.task.await??;
        Ok(())
    }
}

const REPOSITORY_ID: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0111);
const ATTEMPT_ID: Uuid = Uuid::from_u128(0x2000_0000_0000_0000_0000_0000_0000_0111);
const SEGMENT_ID: Uuid = Uuid::from_u128(0x3000_0000_0000_0000_0000_0000_0000_0111);
const FETCH_ATTEMPT_ID: Uuid = Uuid::from_u128(0x2000_0000_0000_0000_0000_0000_0000_0112);
const FETCH_SEGMENT_ID: Uuid = Uuid::from_u128(0x3000_0000_0000_0000_0000_0000_0000_0112);
const MULTI_ROOT_ATTEMPT_ID: Uuid = Uuid::from_u128(0x2000_0000_0000_0000_0000_0000_0000_0113);
const MULTI_ROOT_SEGMENT_ID: Uuid = Uuid::from_u128(0x3000_0000_0000_0000_0000_0000_0000_0113);
const MULTI_ROOT_FETCH_ATTEMPT_ID: Uuid =
    Uuid::from_u128(0x2000_0000_0000_0000_0000_0000_0000_0114);
const MULTI_ROOT_FETCH_SEGMENT_ID: Uuid =
    Uuid::from_u128(0x3000_0000_0000_0000_0000_0000_0000_0114);

#[test]
fn authorized_real_git_clones_and_fetches_a_published_graph() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(clone_contract())
}

#[test]
fn authorized_real_git_mirror_clones_fifty_one_roots() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(multi_root_clone_contract())
}

#[test]
fn clone_reads_only_segments_reachable_from_current_refs() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(reachable_segments_only_contract())
}

async fn reachable_segments_only_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository_and_access(database.client()?).await?;
    let original = real_git_graph()?;
    let original_root = *original.last().ok_or("Git graph is empty")?.id();
    let authority = Arc::new(MemoryStore::default());
    publish_with_store(
        database.client_mut()?,
        authority.as_ref(),
        PublishObjects {
            repository_id: REPOSITORY_ID,
            attempt_id: ATTEMPT_ID,
            receipt_actor_id: None,
            segment_id: SEGMENT_ID,
            updates: main_update(None, original_root)?,
            objects: original,
        },
    )
    .await?;
    let replacement = replacement_git_graph()?;
    let replacement_root = *replacement.last().ok_or("replacement graph is empty")?.id();
    publish_with_store(
        database.client_mut()?,
        authority.as_ref(),
        PublishObjects {
            repository_id: REPOSITORY_ID,
            attempt_id: FETCH_ATTEMPT_ID,
            receipt_actor_id: None,
            segment_id: FETCH_SEGMENT_ID,
            updates: main_update(Some(original_root), replacement_root)?,
            objects: replacement,
        },
    )
    .await?;
    let reads_before_clone = authority.full_read_count();
    let server = RunningServer::start(&mut database, Arc::clone(&authority)).await?;
    let checkout = tempfile::tempdir()?;
    clone_repository(server.address, &checkout.path().join("clone"))?;

    assert_eq!(authority.full_read_count() - reads_before_clone, 1);
    server.stop().await?;
    database.close().await
}

async fn clone_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository_and_access(database.client()?).await?;
    let mut objects = real_git_graph()?;
    let root = *objects.last().ok_or("Git graph is empty")?.id();
    let unreachable = GitObject::new(GitObjectKind::Blob, b"not reachable".to_vec())?;
    let unreachable_id = *unreachable.id();
    objects.push(unreachable);
    let authority = Arc::new(MemoryStore::default());
    publish_with_store(
        database.client_mut()?,
        authority.as_ref(),
        PublishObjects {
            repository_id: REPOSITORY_ID,
            attempt_id: ATTEMPT_ID,
            receipt_actor_id: None,
            segment_id: SEGMENT_ID,
            updates: main_update(None, root)?,
            objects,
        },
    )
    .await?;

    let server = RunningServer::start(&mut database, Arc::clone(&authority)).await?;

    let checkout = tempfile::tempdir()?;
    let destination = checkout.path().join("clone");
    clone_repository(server.address, &destination)?;
    assert_eq!(fs::read(destination.join("README.md"))?, b"hello Forge\n");
    let hidden = Command::new("git")
        .arg("-C")
        .arg(&destination)
        .args(["cat-file", "-e", &unreachable_id.to_string()])
        .output()?;
    assert!(!hidden.status.success());

    let updated_objects = updated_git_graph(root)?;
    let updated_root = *updated_objects
        .last()
        .ok_or("updated Git graph is empty")?
        .id();
    publish_with_store(
        database.client_mut()?,
        authority.as_ref(),
        PublishObjects {
            repository_id: REPOSITORY_ID,
            attempt_id: FETCH_ATTEMPT_ID,
            receipt_actor_id: None,
            segment_id: FETCH_SEGMENT_ID,
            updates: main_update(Some(root), updated_root)?,
            objects: updated_objects,
        },
    )
    .await?;
    assert_eq!(fetch_repository(&destination)?, updated_root.to_string());

    server.stop().await?;
    database.close().await
}

async fn multi_root_clone_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository_and_access(database.client()?).await?;
    let MultiRootGraph {
        objects,
        updates,
        roots,
    } = multi_root_git_graph(0, None)?;
    let authority = Arc::new(MemoryStore::default());
    publish_with_store(
        database.client_mut()?,
        authority.as_ref(),
        PublishObjects {
            repository_id: REPOSITORY_ID,
            attempt_id: MULTI_ROOT_ATTEMPT_ID,
            receipt_actor_id: None,
            segment_id: MULTI_ROOT_SEGMENT_ID,
            updates,
            objects,
        },
    )
    .await?;

    let server = RunningServer::start(&mut database, Arc::clone(&authority)).await?;

    let checkout = tempfile::tempdir()?;
    let destination = checkout.path().join("mirror.git");
    clone_mirror_repository(server.address, &destination)?;
    assert_eq!(repository_ref_count(&destination)?, 51);
    assert_repository_integrity(&destination)?;

    let MultiRootGraph {
        objects,
        updates,
        roots: updated_roots,
    } = multi_root_git_graph(1, Some(&roots))?;
    publish_with_store(
        database.client_mut()?,
        authority.as_ref(),
        PublishObjects {
            repository_id: REPOSITORY_ID,
            attempt_id: MULTI_ROOT_FETCH_ATTEMPT_ID,
            receipt_actor_id: None,
            segment_id: MULTI_ROOT_FETCH_SEGMENT_ID,
            updates,
            objects,
        },
    )
    .await?;
    fetch_mirror_repository(&destination)?;
    let updated_main = updated_roots
        .first()
        .ok_or_else(|| std::io::Error::other("multi-root fixture omitted main"))?;
    assert_eq!(
        resolve_ref(&destination, "refs/heads/main")?,
        updated_main.to_string()
    );
    assert_repository_integrity(&destination)?;

    server.stop().await?;
    database.close().await
}

fn main_update(
    expected_object_id: Option<forge_core::GitObjectId>,
    new_object_id: forge_core::GitObjectId,
) -> TestResult<Vec<PublishRefUpdate>> {
    Ok(vec![PublishRefUpdate {
        ref_name: GitRefName::new("refs/heads/main".to_owned())?,
        expected_object_id,
        new_object_id: Some(new_object_id),
    }])
}

fn clone_repository(address: std::net::SocketAddr, destination: &std::path::Path) -> TestResult {
    let output = Command::new("git")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "-c",
            "http.extraHeader=Authorization: Basic Zm9yZ2U6Zm9yZ2UtY2xvbmUtdG9rZW4=",
            "clone",
            "--quiet",
            &format!("http://{address}/test-owner/repository-{REPOSITORY_ID}"),
        ])
        .arg(destination)
        .output()?;
    assert!(
        output.status.success(),
        "git clone failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn clone_mirror_repository(
    address: std::net::SocketAddr,
    destination: &std::path::Path,
) -> TestResult {
    let output = Command::new("git")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "-c",
            "http.extraHeader=Authorization: Basic Zm9yZ2U6Zm9yZ2UtY2xvbmUtdG9rZW4=",
            "clone",
            "--mirror",
            "--quiet",
            &format!("http://{address}/test-owner/repository-{REPOSITORY_ID}"),
        ])
        .arg(destination)
        .output()?;
    assert!(
        output.status.success(),
        "git clone --mirror failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn repository_ref_count(repository: &std::path::Path) -> TestResult<usize> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(["for-each-ref", "--format=%(refname)", "refs/heads"])
        .output()?;
    assert!(output.status.success());
    Ok(output.stdout.split(|byte| *byte == b'\n').count() - 1)
}

fn fetch_mirror_repository(repository: &std::path::Path) -> TestResult {
    let output = Command::new("git")
        .env("GIT_TERMINAL_PROMPT", "0")
        .arg("-C")
        .arg(repository)
        .args([
            "-c",
            "http.extraHeader=Authorization: Basic Zm9yZ2U6Zm9yZ2UtY2xvbmUtdG9rZW4=",
            "fetch",
            "--quiet",
            "origin",
        ])
        .output()?;
    assert!(
        output.status.success(),
        "git fetch failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn resolve_ref(repository: &std::path::Path, reference: &str) -> TestResult<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(["rev-parse", reference])
        .output()?;
    assert!(output.status.success());
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn assert_repository_integrity(repository: &std::path::Path) -> TestResult {
    let output = Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(["fsck", "--full"])
        .output()?;
    assert!(
        output.status.success(),
        "git fsck failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn fetch_repository(destination: &std::path::Path) -> TestResult<String> {
    let fetched = Command::new("git")
        .env("GIT_TERMINAL_PROMPT", "0")
        .arg("-C")
        .arg(destination)
        .args([
            "-c",
            "http.extraHeader=Authorization: Basic Zm9yZ2U6Zm9yZ2UtY2xvbmUtdG9rZW4=",
            "fetch",
            "--quiet",
            "origin",
        ])
        .output()?;
    assert!(
        fetched.status.success(),
        "git fetch failed: {}",
        String::from_utf8_lossy(&fetched.stderr)
    );
    let root = Command::new("git")
        .arg("-C")
        .arg(destination)
        .args(["rev-parse", "refs/remotes/origin/main"])
        .output()?;
    assert!(root.status.success());
    Ok(String::from_utf8(root.stdout)?.trim().to_owned())
}

async fn seed_repository_and_access(client: &tokio_postgres::Client) -> TestResult {
    let actor_id = Uuid::from_u128(0x4000_0000_0000_0000_0000_0000_0000_0111);
    let credential_id = Uuid::from_u128(0x5000_0000_0000_0000_0000_0000_0000_0111);
    let digest: [u8; 32] = Sha256::digest(b"forge-clone-token").into();
    crate::test_support::insert_test_repository(client, REPOSITORY_ID).await?;
    client
        .execute(
            "INSERT INTO actors (id, kind, handle) VALUES ($1, 'service', 'clone-test')",
            &[&actor_id],
        )
        .await?;
    client
        .execute(
            "INSERT INTO credentials \
             (id, actor_id, repository_id, token_digest, expires_at) \
             VALUES ($1, $2, $3, $4, CURRENT_TIMESTAMP + INTERVAL '5 minutes')",
            &[
                &credential_id,
                &actor_id,
                &REPOSITORY_ID,
                &digest.as_slice(),
            ],
        )
        .await?;
    client
        .execute(
            "INSERT INTO repository_permissions (repository_id, actor_id, permission) \
             VALUES ($1, $2, 'read')",
            &[&REPOSITORY_ID, &actor_id],
        )
        .await?;
    Ok(())
}

fn real_git_graph() -> TestResult<Vec<GitObject>> {
    let blob = GitObject::new(GitObjectKind::Blob, b"hello Forge\n".to_vec())?;
    let mut tree_body = b"100644 README.md\0".to_vec();
    tree_body.extend_from_slice(blob.id().as_bytes());
    let tree = GitObject::new(GitObjectKind::Tree, tree_body)?;
    let commit_body = format!(
        "tree {}\nauthor Forge <forge@example.com> 0 +0000\ncommitter Forge <forge@example.com> 0 +0000\n\ninitial\n",
        tree.id(),
    )
    .into_bytes();
    let commit = GitObject::new(GitObjectKind::Commit, commit_body)?;
    Ok(vec![blob, tree, commit])
}

fn multi_root_git_graph(
    revision: usize,
    expected_roots: Option<&[forge_core::GitObjectId]>,
) -> TestResult<MultiRootGraph> {
    let blob = GitObject::new(
        GitObjectKind::Blob,
        format!("shared {revision}\n").into_bytes(),
    )?;
    let mut tree_body = b"100644 shared.txt\0".to_vec();
    tree_body.extend_from_slice(blob.id().as_bytes());
    let tree = GitObject::new(GitObjectKind::Tree, tree_body)?;
    let tree_id = *tree.id();
    let mut objects = vec![blob, tree];
    let mut updates = Vec::with_capacity(51);
    let mut roots = Vec::with_capacity(51);

    for index in 0..51 {
        let timestamp = revision * 100 + index;
        let commit_body = format!(
            "tree {tree_id}\nauthor Forge <forge@example.com> {timestamp} +0000\ncommitter Forge <forge@example.com> {timestamp} +0000\n\nroot {revision}-{index}\n",
        )
        .into_bytes();
        let commit = GitObject::new(GitObjectKind::Commit, commit_body)?;
        let ref_name = if index == 0 {
            "refs/heads/main".to_owned()
        } else {
            format!("refs/heads/root-{index:02}")
        };
        let expected_object_id = expected_roots
            .map(|roots| {
                roots.get(index).copied().ok_or_else(|| {
                    std::io::Error::other("multi-root fixture omitted an expected root")
                })
            })
            .transpose()?;
        updates.push(PublishRefUpdate {
            ref_name: GitRefName::new(ref_name)?,
            expected_object_id,
            new_object_id: Some(*commit.id()),
        });
        roots.push(*commit.id());
        objects.push(commit);
    }

    Ok(MultiRootGraph {
        objects,
        updates,
        roots,
    })
}

fn updated_git_graph(parent: forge_core::GitObjectId) -> TestResult<Vec<GitObject>> {
    let blob = GitObject::new(GitObjectKind::Blob, b"hello again\n".to_vec())?;
    let mut tree_body = b"100644 README.md\0".to_vec();
    tree_body.extend_from_slice(blob.id().as_bytes());
    let tree = GitObject::new(GitObjectKind::Tree, tree_body)?;
    let commit_body = format!(
        "tree {}\nparent {parent}\nauthor Forge <forge@example.com> 1 +0000\ncommitter Forge <forge@example.com> 1 +0000\n\nupdate\n",
        tree.id(),
    )
    .into_bytes();
    let commit = GitObject::new(GitObjectKind::Commit, commit_body)?;
    Ok(vec![blob, tree, commit])
}

fn replacement_git_graph() -> TestResult<Vec<GitObject>> {
    let blob = GitObject::new(GitObjectKind::Blob, b"replacement history\n".to_vec())?;
    let mut tree_body = b"100644 README.md\0".to_vec();
    tree_body.extend_from_slice(blob.id().as_bytes());
    let tree = GitObject::new(GitObjectKind::Tree, tree_body)?;
    let commit_body = format!(
        "tree {}\nauthor Forge <forge@example.com> 2 +0000\ncommitter Forge <forge@example.com> 2 +0000\n\nreplacement\n",
        tree.id(),
    )
    .into_bytes();
    let commit = GitObject::new(GitObjectKind::Commit, commit_body)?;
    Ok(vec![blob, tree, commit])
}
