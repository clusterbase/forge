use std::{
    collections::HashMap, error::Error, future::pending, ops::Range, sync::Arc, time::Duration,
};

use forge_core::GitRefName;
use forge_objects::{GitObject, ObjectStoreError};
use forge_postgres::migrate;
use tokio::sync::{Mutex, Semaphore, oneshot};

use super::*;

use crate::support::TestDatabase;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

const REPOSITORY_ID: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0091);
const ATTEMPT_ID: Uuid = Uuid::from_u128(0x2000_0000_0000_0000_0000_0000_0000_0091);
const SEGMENT_ID: Uuid = Uuid::from_u128(0x3000_0000_0000_0000_0000_0000_0000_0091);

#[test]
fn invalid_atomic_updates_are_rejected_before_publication() -> TestResult {
    assert!(matches!(
        validate_ref_updates(&[]),
        Err(PublicationWorkflowError::Publication(
            PublicationError::RefUpdateCount { actual: 0, .. }
        ))
    ));
    let update = PublishRefUpdate {
        ref_name: GitRefName::new("refs/heads/main".to_owned())?,
        expected_object_id: None,
        new_object_id: Some(GitObjectId::from_sha1([1; 20])),
    };
    assert!(matches!(
        validate_ref_updates(&[update.clone(), update]),
        Err(PublicationWorkflowError::Publication(
            PublicationError::DuplicateRef
        ))
    ));
    let invalid = PublishRefUpdate {
        ref_name: GitRefName::new("refs/heads/missing".to_owned())?,
        expected_object_id: None,
        new_object_id: None,
    };
    assert!(matches!(
        validate_ref_updates(&[invalid]),
        Err(PublicationWorkflowError::Publication(
            PublicationError::InvalidRefTransition
        ))
    ));
    Ok(())
}

#[test]
fn cancelled_publication_remains_protected_until_lease_recovery() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(cancelled_publication_contract())
}

#[test]
fn stalled_upload_fails_before_its_lease_can_expire() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(30), stalled_upload_contract()).await?
    })
}

#[test]
fn successful_publication_exports_every_durability_stage() -> TestResult {
    let telemetry = crate::Telemetry::install_metrics_for_test()?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(successful_observability_contract())?;

    let rendered = telemetry.render_metrics()?;
    for stage in [
        "attempt",
        "validation",
        "protection",
        "upload",
        "verification",
        "commit",
    ] {
        assert!(rendered.lines().any(|line| {
            line.starts_with("forge_publication_stage_total")
                && line.contains(&format!("stage=\"{stage}\""))
                && line.contains("outcome=\"success\"")
        }));
        assert!(rendered.lines().any(|line| {
            line.starts_with("forge_publication_stage_duration_seconds")
                && line.contains(&format!("stage=\"{stage}\""))
                && line.contains("outcome=\"success\"")
        }));
    }
    assert!(rendered.lines().any(|line| {
        line.starts_with("forge_publication_stage_total")
            && line.contains("stage=\"validation\"")
            && line.contains("outcome=\"failure\"")
    }));
    assert!(rendered.lines().any(|line| {
        line.starts_with("forge_publication_stage_total")
            && line.contains("stage=\"upload\"")
            && line.contains("outcome=\"cancelled\"")
    }));
    Ok(())
}

async fn successful_observability_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    crate::test_support::insert_test_repository(database.client()?, REPOSITORY_ID).await?;
    let object = GitObject::new(GitObjectKind::Blob, b"observed upload".to_vec())?;
    let root = *object.id();
    let publication = PublishObjects {
        repository_id: REPOSITORY_ID,
        attempt_id: ATTEMPT_ID,
        receipt_actor_id: None,
        segment_id: SEGMENT_ID,
        updates: vec![PublishRefUpdate {
            ref_name: GitRefName::new("refs/tags/test".to_owned())?,
            expected_object_id: None,
            new_object_id: Some(root),
        }],
        objects: vec![object],
    };
    let store = BlockingStore::default();
    store.release.add_permits(1);

    publish_with_store(database.client_mut()?, &store, publication).await?;
    let context = PublicationContext::new(REPOSITORY_ID, ATTEMPT_ID, SEGMENT_ID);
    assert!(
        observe(context, PublicationStage::Validation, async {
            Err::<(), _>("expected validation failure")
        })
        .await
        .is_err()
    );
    let (started_tx, started_rx) = oneshot::channel();
    let cancellation = async move {
        let _started = started_tx.send(());
        pending::<Result<(), &'static str>>().await
    };
    let cancelled = tokio::spawn(observe(context, PublicationStage::Upload, cancellation));
    started_rx
        .await
        .map_err(|_| std::io::Error::other("observed cancellation task stopped before startup"))?;
    cancelled.abort();
    assert!(matches!(cancelled.await, Err(error) if error.is_cancelled()));
    database.close().await
}

async fn cancelled_publication_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    crate::test_support::insert_test_repository(database.client()?, REPOSITORY_ID).await?;
    let object = GitObject::new(GitObjectKind::Blob, b"cancelled upload".to_vec())?;
    let root = *object.id();
    let publication = PublishObjects {
        repository_id: REPOSITORY_ID,
        attempt_id: ATTEMPT_ID,
        receipt_actor_id: None,
        segment_id: SEGMENT_ID,
        updates: vec![PublishRefUpdate {
            ref_name: GitRefName::new("refs/tags/test".to_owned())?,
            expected_object_id: None,
            new_object_id: Some(root),
        }],
        objects: vec![object],
    };
    let store = BlockingStore::default();
    let task_store = store.clone();
    let mut client = database.additional_client().await?;
    let publication_task =
        tokio::spawn(
            async move { publish_with_store(&mut client, &task_store, publication).await },
        );

    tokio::time::timeout(Duration::from_secs(5), store.created.acquire())
        .await??
        .forget();
    let object_key =
        format!("repositories/{REPOSITORY_ID}/attempts/{ATTEMPT_ID}/segments/{SEGMENT_ID}");
    let registered: i64 = database
        .client()?
        .query_one(
            "SELECT count(*) FROM publication_uploads WHERE object_key = $1",
            &[&object_key],
        )
        .await?
        .try_get(0)?;
    assert_eq!(registered, 1);
    let maintenance = crate::maintain_publications(database.client()?).await?;
    assert_eq!(maintenance.expired_attempts(), 0);
    assert_eq!(maintenance.quarantined_uploads(), 0);
    assert!(store.contains(&object_key).await);

    publication_task.abort();
    let cancellation = publication_task.await;
    assert!(matches!(cancellation, Err(error) if error.is_cancelled()));
    database
        .client()?
        .execute(
            "UPDATE publication_attempts \
             SET lease_expires_at = CURRENT_TIMESTAMP - INTERVAL '1 second' \
             WHERE repository_id = $1 AND id = $2",
            &[&REPOSITORY_ID, &ATTEMPT_ID],
        )
        .await?;
    let maintenance = crate::maintain_publications(database.client()?).await?;
    assert_eq!(maintenance.expired_attempts(), 1);
    assert_eq!(maintenance.quarantined_uploads(), 1);
    assert!(store.contains(&object_key).await);
    database.close().await
}

async fn stalled_upload_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    crate::test_support::insert_test_repository(database.client()?, REPOSITORY_ID).await?;
    let object = GitObject::new(GitObjectKind::Blob, b"stalled upload".to_vec())?;
    let root = *object.id();
    let publication = PublishObjects {
        repository_id: REPOSITORY_ID,
        attempt_id: ATTEMPT_ID,
        receipt_actor_id: None,
        segment_id: SEGMENT_ID,
        updates: vec![PublishRefUpdate {
            ref_name: GitRefName::new("refs/tags/test".to_owned())?,
            expected_object_id: None,
            new_object_id: Some(root),
        }],
        objects: vec![object],
    };
    let store = BlockingStore::default();

    let result = publish_with_store_timeout(
        database.client_mut()?,
        &store,
        publication,
        Duration::from_millis(20),
    )
    .await;
    assert!(matches!(
        result,
        Err(PublicationWorkflowError::ObjectOperationTimedOut)
    ));
    let state = database
        .client()?
        .query_one(
            "SELECT state, lease_expires_at IS NULL FROM publication_attempts \
             WHERE repository_id = $1 AND id = $2",
            &[&REPOSITORY_ID, &ATTEMPT_ID],
        )
        .await?;
    assert_eq!(state.try_get::<_, &str>(0)?, "failed");
    assert!(state.try_get::<_, bool>(1)?);
    let maintenance = crate::maintain_publications(database.client()?).await?;
    assert_eq!(maintenance.quarantined_uploads(), 1);
    database.close().await
}

#[derive(Clone)]
struct BlockingStore {
    values: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    created: Arc<Semaphore>,
    release: Arc<Semaphore>,
}

impl Default for BlockingStore {
    fn default() -> Self {
        Self {
            values: Arc::default(),
            created: Arc::new(Semaphore::new(0)),
            release: Arc::new(Semaphore::new(0)),
        }
    }
}

impl BlockingStore {
    async fn contains(&self, key: &str) -> bool {
        self.values.lock().await.contains_key(key)
    }
}

impl ImmutableStore for BlockingStore {
    async fn create(&self, key: &str, bytes: Vec<u8>) -> Result<[u8; 32], ObjectStoreError> {
        self.values.lock().await.insert(key.to_owned(), bytes);
        self.created.add_permits(1);
        self.release
            .acquire()
            .await
            .map_err(|_| ObjectStoreError::NotFound)?
            .forget();
        Ok([9; 32])
    }

    async fn read(&self, key: &str, _maximum: usize) -> Result<Vec<u8>, ObjectStoreError> {
        self.values
            .lock()
            .await
            .get(key)
            .cloned()
            .ok_or(ObjectStoreError::NotFound)
    }

    async fn read_range(
        &self,
        _key: &str,
        _range: Range<u64>,
    ) -> Result<Vec<u8>, ObjectStoreError> {
        Err(ObjectStoreError::NotFound)
    }
}
