use std::{future::Future, ops::Range};

use forge_objects::{ImmutableObjectStore, ObjectStoreError};

pub(crate) trait ImmutableStore: Sync {
    fn create(
        &self,
        key: &str,
        bytes: Vec<u8>,
    ) -> impl Future<Output = Result<[u8; 32], ObjectStoreError>> + Send;

    fn read(
        &self,
        key: &str,
        maximum: usize,
    ) -> impl Future<Output = Result<Vec<u8>, ObjectStoreError>> + Send;

    fn read_range(
        &self,
        key: &str,
        range: Range<u64>,
    ) -> impl Future<Output = Result<Vec<u8>, ObjectStoreError>> + Send;
}

impl ImmutableStore for ImmutableObjectStore {
    async fn create(&self, key: &str, bytes: Vec<u8>) -> Result<[u8; 32], ObjectStoreError> {
        Self::create(self, key, bytes)
            .await
            .map(|checksum| *checksum.as_bytes())
    }

    async fn read(&self, key: &str, maximum: usize) -> Result<Vec<u8>, ObjectStoreError> {
        Self::read(self, key, maximum).await
    }

    async fn read_range(&self, key: &str, range: Range<u64>) -> Result<Vec<u8>, ObjectStoreError> {
        Self::read_range(self, key, range).await
    }
}
