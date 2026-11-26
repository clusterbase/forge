use forge_core::GitObjectId;
use forge_postgres::{RepositoryRefError, load_published_ref_snapshot};
use thiserror::Error;
use tokio_postgres::Client;
use uuid::Uuid;

use crate::{
    ObjectReader,
    git_fetch::{FetchGraphError, GraphReadMode, load_graph},
    storage::ImmutableStore,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct IntegrityReport {
    pub(super) ref_count: usize,
    pub(super) object_count: usize,
    pub(super) object_bytes: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum IntegrityMode {
    Check,
    RepairCaches,
}

pub(super) async fn check_repository<S: ImmutableStore>(
    client: &Client,
    authority: &S,
    reader: &ObjectReader,
    repository_id: Uuid,
    mode: IntegrityMode,
) -> Result<IntegrityReport, RepositoryIntegrityError> {
    let snapshot = load_published_ref_snapshot(client, repository_id)
        .await?
        .ok_or(RepositoryIntegrityError::NotFound)?;
    let roots = snapshot
        .refs()
        .iter()
        .map(forge_postgres::PublishedRef::object_id)
        .collect::<Vec<GitObjectId>>();
    let objects = load_graph(
        client,
        authority,
        reader,
        repository_id,
        &roots,
        match mode {
            IntegrityMode::Check => GraphReadMode::Authority,
            IntegrityMode::RepairCaches => GraphReadMode::AuthorityAndRefresh,
        },
    )
    .await?;
    let object_bytes = objects
        .iter()
        .try_fold(0_u64, |total, object| {
            total.checked_add(u64::try_from(object.data().len()).unwrap_or(u64::MAX))
        })
        .ok_or(RepositoryIntegrityError::SizeOverflow)?;
    Ok(IntegrityReport {
        ref_count: snapshot.refs().len(),
        object_count: objects.len(),
        object_bytes,
    })
}

#[derive(Debug, Error)]
pub(super) enum RepositoryIntegrityError {
    #[error("repository was not found")]
    NotFound,
    #[error("repository ref snapshot failed: {0}")]
    Refs(#[from] RepositoryRefError),
    #[error("published graph failed integrity validation: {0}")]
    Graph(#[from] FetchGraphError),
    #[error("published graph byte count overflowed")]
    SizeOverflow,
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use forge_core::{GitObjectKind, GitRefName};
    use forge_objects::GitObject;
    use forge_postgres::migrate;
    use uuid::Uuid;

    use super::{IntegrityMode, RepositoryIntegrityError, check_repository};
    use crate::{
        ObjectReader, PublishObjects, PublishRefUpdate,
        git_fetch::{FetchGraphError, GraphReadMode, load_graph},
        publication_workflow::publish_with_store,
        support::TestDatabase,
        test_store::{MemoryStore, StoreFault},
    };

    type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

    const REPOSITORY_ID: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0131);
    const ATTEMPT_ID: Uuid = Uuid::from_u128(0x2000_0000_0000_0000_0000_0000_0000_0131);
    const SEGMENT_ID: Uuid = Uuid::from_u128(0x3000_0000_0000_0000_0000_0000_0000_0131);

    #[test]
    fn authoritative_check_bypasses_disposable_caches() -> TestResult {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?
            .block_on(integrity_contract())
    }

    async fn integrity_contract() -> TestResult {
        let mut database = TestDatabase::start(&[]).await?;
        migrate(database.client_mut()?).await?;
        crate::test_support::insert_test_repository(database.client()?, REPOSITORY_ID).await?;
        let objects = graph()?;
        let root = *objects.last().ok_or("graph was empty")?.id();
        let expected_bytes = objects
            .iter()
            .try_fold(0_u64, |total, object| {
                total.checked_add(u64::try_from(object.data().len()).unwrap_or(u64::MAX))
            })
            .ok_or("graph size overflowed")?;
        let authority = MemoryStore::default();
        publish_with_store(
            database.client_mut()?,
            &authority,
            PublishObjects {
                repository_id: REPOSITORY_ID,
                attempt_id: ATTEMPT_ID,
                receipt_actor_id: None,
                segment_id: SEGMENT_ID,
                updates: vec![PublishRefUpdate {
                    ref_name: GitRefName::new("refs/heads/main".to_owned())?,
                    expected_object_id: None,
                    new_object_id: Some(root),
                }],
                objects,
            },
        )
        .await?;
        let cache = tempfile::tempdir()?;
        let reader = ObjectReader::new(cache.path(), 1_024 * 1_024, 1_024 * 1_024)?;

        let report = check_repository(
            database.client()?,
            &authority,
            &reader,
            REPOSITORY_ID,
            IntegrityMode::Check,
        )
        .await?;
        assert_eq!(report.ref_count, 1);
        assert_eq!(report.object_count, 3);
        assert_eq!(report.object_bytes, expected_bytes);
        assert_eq!(authority.range_read_count(), 3);

        assert_cache_repair(database.client()?, &authority, &reader, root).await?;
        database.close().await
    }

    async fn assert_cache_repair(
        client: &tokio_postgres::Client,
        authority: &MemoryStore,
        reader: &ObjectReader,
        root: forge_core::GitObjectId,
    ) -> TestResult {
        let failed_authority = authority.faulted(StoreFault::Read);
        let error = load_graph(
            client,
            &failed_authority,
            reader,
            REPOSITORY_ID,
            &[root],
            GraphReadMode::Cached,
        )
        .await
        .err()
        .ok_or("ordinary check unexpectedly populated caches")?;
        assert!(matches!(error, FetchGraphError::Read(_)));

        check_repository(
            client,
            authority,
            reader,
            REPOSITORY_ID,
            IntegrityMode::RepairCaches,
        )
        .await?;
        assert_eq!(authority.range_read_count(), 7);

        let cached = load_graph(
            client,
            &failed_authority,
            reader,
            REPOSITORY_ID,
            &[root],
            GraphReadMode::Cached,
        )
        .await?;
        assert_eq!(cached.len(), 3);
        assert_eq!(authority.range_read_count(), 7);
        let error = check_repository(
            client,
            &failed_authority,
            reader,
            REPOSITORY_ID,
            IntegrityMode::Check,
        )
        .await
        .err()
        .ok_or("authority failure was hidden by caches")?;
        assert!(matches!(error, RepositoryIntegrityError::Graph(_)));
        assert_eq!(authority.range_read_count(), 8);

        Ok(())
    }

    fn graph() -> TestResult<Vec<GitObject>> {
        let blob = GitObject::new(GitObjectKind::Blob, b"integrity\n".to_vec())?;
        let mut tree_body = b"100644 proof.txt\0".to_vec();
        tree_body.extend_from_slice(blob.id().as_bytes());
        let tree = GitObject::new(GitObjectKind::Tree, tree_body)?;
        let commit = GitObject::new(
            GitObjectKind::Commit,
            format!(
                "tree {}\nauthor Forge <forge@example.com> 0 +0000\n\
                 committer Forge <forge@example.com> 0 +0000\n\nintegrity\n",
                tree.id()
            )
            .into_bytes(),
        )?;
        Ok(vec![blob, tree, commit])
    }
}
