use std::{sync::Arc, time::Duration};

use tokio::{
    sync::{Semaphore, watch},
    task::AbortHandle,
    time::{Instant, MissedTickBehavior},
};
use tokio_postgres::Client;

const REPOSITORY_EVENT_POLL_PERIOD: Duration = Duration::from_millis(250);
const REPOSITORY_EVENT_READ_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONCURRENT_REPOSITORY_EVENT_STREAMS: usize = 64;

#[derive(Debug, thiserror::Error)]
enum ReadHighWaterError {
    #[error(transparent)]
    Database(#[from] tokio_postgres::Error),
    #[error("repository event high-water sequence is invalid")]
    InvalidSequence,
}

#[derive(Clone)]
pub(crate) struct RepositoryEventWakeups {
    inner: Arc<WakeupInner>,
}

#[derive(Clone)]
pub(crate) struct RepositoryEventDependencies {
    pub(crate) cursor_key: [u8; 32],
    pub(crate) wakeups: RepositoryEventWakeups,
    pub(crate) stream_slots: Arc<Semaphore>,
}

impl RepositoryEventDependencies {
    pub(crate) fn new(cursor_key: [u8; 32], wakeups: RepositoryEventWakeups) -> Self {
        Self {
            cursor_key,
            wakeups,
            stream_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_REPOSITORY_EVENT_STREAMS)),
        }
    }
}

struct WakeupInner {
    high_water: watch::Sender<u64>,
    shutdown: watch::Sender<bool>,
    task: AbortHandle,
}

impl RepositoryEventWakeups {
    pub(crate) fn spawn(database: Arc<Client>) -> Self {
        let (high_water, _) = watch::channel(0);
        let (shutdown, task_shutdown) = watch::channel(false);
        let task_high_water = high_water.clone();
        let task = tokio::spawn(async move {
            poll_high_water(database, task_high_water, task_shutdown).await;
        });
        Self {
            inner: Arc::new(WakeupInner {
                high_water,
                shutdown,
                task: task.abort_handle(),
            }),
        }
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<u64> {
        self.inner.high_water.subscribe()
    }

    pub(crate) fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.inner.shutdown.subscribe()
    }

    pub(crate) fn shutdown(&self) {
        self.inner.shutdown.send_replace(true);
    }
}

impl Drop for WakeupInner {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn poll_high_water(
    database: Arc<Client>,
    high_water: watch::Sender<u64>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut schedule = tokio::time::interval_at(
        Instant::now() + REPOSITORY_EVENT_POLL_PERIOD,
        REPOSITORY_EVENT_POLL_PERIOD,
    );
    schedule.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = schedule.tick() => {}
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return;
                }
                continue;
            }
        }
        let read = tokio::time::timeout(REPOSITORY_EVENT_READ_TIMEOUT, read_high_water(&database));
        let result = tokio::select! {
            result = read => result,
            _ = shutdown.changed() => return,
        };
        match result {
            Ok(Ok(current)) if current != *high_water.borrow() => {
                high_water.send_replace(current);
            }
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                tracing::warn!(%error, "repository event wake-up query failed");
            }
            Err(_) => tracing::warn!("repository event wake-up query timed out"),
        }
    }
}

async fn read_high_water(database: &Client) -> Result<u64, ReadHighWaterError> {
    let value = database
        .query_one(
            "SELECT COALESCE(MAX(sequence), 0)::BIGINT FROM repository_audit_events",
            &[],
        )
        .await?
        .try_get::<_, i64>(0)?;
    u64::try_from(value).map_err(|_| ReadHighWaterError::InvalidSequence)
}
