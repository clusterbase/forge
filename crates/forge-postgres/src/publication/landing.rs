use super::{
    PublicationError, PublicationRows, PublishSegment, ValidatedMetadata, catalog_publication,
    lock_repository_and_attempt,
};
use tokio_postgres::Transaction;
use uuid::Uuid;

pub(crate) async fn catalog_landing_segment(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    attempt_id: Uuid,
    segment: &PublishSegment,
    generation: i64,
) -> Result<(), PublicationError> {
    let metadata = ValidatedMetadata::new(segment)?;
    match lock_repository_and_attempt(
        transaction,
        repository_id,
        attempt_id,
        Some(&segment.object_key),
    )
    .await?
    {
        PublicationRows::MissingRepository => return Err(PublicationError::RepositoryNotFound),
        PublicationRows::AttemptNotActive => return Err(PublicationError::AttemptNotActive),
        PublicationRows::Ready {
            upload_key_prefix,
            upload_protected,
        } => {
            if !object_key_belongs_to_attempt(&upload_key_prefix, &segment.object_key) {
                return Err(PublicationError::ObjectKeyOutsideAttempt);
            }
            if !upload_protected {
                return Err(PublicationError::ObjectKeyNotProtected);
            }
        }
    }
    catalog_publication(
        transaction,
        repository_id,
        attempt_id,
        Some((segment, &metadata)),
        generation,
    )
    .await
}

pub(super) fn object_key_belongs_to_attempt(upload_key_prefix: &str, object_key: &str) -> bool {
    upload_key_prefix.ends_with('/')
        && object_key
            .strip_prefix(upload_key_prefix)
            .is_some_and(|suffix| {
                !suffix.is_empty()
                    && suffix.split('/').all(|component| {
                        !component.is_empty() && component != "." && component != ".."
                    })
            })
}
