use std::{
    collections::HashMap,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use forge_objects::ObjectStoreError;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use crate::storage::ImmutableStore;

pub(super) struct MemoryStore {
    values: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    fault: StoreFault,
    fail_create_once: Arc<AtomicBool>,
    full_reads: Arc<AtomicUsize>,
    range_reads: Arc<AtomicUsize>,
}

impl Default for MemoryStore {
    fn default() -> Self {
        Self {
            values: Arc::default(),
            fault: StoreFault::None,
            fail_create_once: Arc::default(),
            full_reads: Arc::default(),
            range_reads: Arc::default(),
        }
    }
}

impl MemoryStore {
    pub(super) fn failing_create() -> Self {
        Self {
            values: Arc::default(),
            fault: StoreFault::Create,
            fail_create_once: Arc::default(),
            full_reads: Arc::default(),
            range_reads: Arc::default(),
        }
    }

    pub(super) fn failing_first_create() -> Self {
        Self {
            fail_create_once: Arc::new(AtomicBool::new(true)),
            ..Self::default()
        }
    }

    pub(super) fn faulted(&self, fault: StoreFault) -> Self {
        Self {
            values: Arc::clone(&self.values),
            fault,
            fail_create_once: Arc::clone(&self.fail_create_once),
            full_reads: Arc::clone(&self.full_reads),
            range_reads: Arc::clone(&self.range_reads),
        }
    }

    pub(super) async fn len(&self) -> usize {
        self.values.lock().await.len()
    }

    pub(super) fn full_read_count(&self) -> usize {
        self.full_reads.load(Ordering::Acquire)
    }

    pub(super) fn range_read_count(&self) -> usize {
        self.range_reads.load(Ordering::Acquire)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum StoreFault {
    None,
    Create,
    Read,
    CorruptRead,
}

impl ImmutableStore for MemoryStore {
    async fn create(&self, key: &str, bytes: Vec<u8>) -> Result<[u8; 32], ObjectStoreError> {
        if self.fault == StoreFault::Create || self.fail_create_once.swap(false, Ordering::AcqRel) {
            return Err(ObjectStoreError::AlreadyExists);
        }
        let mut values = self.values.lock().await;
        if values.contains_key(key) {
            return Err(ObjectStoreError::AlreadyExists);
        }
        let checksum = Sha256::digest(&bytes).into();
        values.insert(key.to_owned(), bytes);
        drop(values);
        Ok(checksum)
    }

    async fn read(&self, key: &str, maximum: usize) -> Result<Vec<u8>, ObjectStoreError> {
        self.full_reads.fetch_add(1, Ordering::AcqRel);
        if self.fault == StoreFault::Read {
            return Err(ObjectStoreError::NotFound);
        }
        let mut bytes = self
            .values
            .lock()
            .await
            .get(key)
            .cloned()
            .ok_or(ObjectStoreError::NotFound)?;
        if bytes.len() > maximum {
            return Err(ObjectStoreError::ObjectTooLarge {
                actual: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
                maximum: u64::try_from(maximum).unwrap_or(u64::MAX),
            });
        }
        if self.fault == StoreFault::CorruptRead {
            let last = bytes.last_mut().ok_or(ObjectStoreError::NotFound)?;
            *last ^= 0xff;
        }
        Ok(bytes)
    }

    async fn read_range(&self, key: &str, range: Range<u64>) -> Result<Vec<u8>, ObjectStoreError> {
        self.range_reads.fetch_add(1, Ordering::AcqRel);
        if self.fault == StoreFault::Read {
            return Err(ObjectStoreError::NotFound);
        }
        let bytes = self
            .values
            .lock()
            .await
            .get(key)
            .cloned()
            .ok_or(ObjectStoreError::NotFound)?;
        let start = usize::try_from(range.start).map_err(|_| ObjectStoreError::InvalidRange)?;
        let end = usize::try_from(range.end).map_err(|_| ObjectStoreError::InvalidRange)?;
        let mut result = bytes
            .get(start..end)
            .map(<[u8]>::to_vec)
            .ok_or(ObjectStoreError::InvalidRange)?;
        if self.fault == StoreFault::CorruptRead {
            let last = result.last_mut().ok_or(ObjectStoreError::NotFound)?;
            *last ^= 0xff;
        }
        Ok(result)
    }
}
