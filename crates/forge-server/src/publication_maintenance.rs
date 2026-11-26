use forge_postgres::{
    MAX_PUBLICATION_MAINTENANCE_BATCH, PublicationAttemptError, expire_stale_publication_attempts,
    quarantine_unpublished_uploads,
};
use tokio_postgres::Client;

use crate::telemetry::record_publication_maintenance;

/// Bounded result of one publication-recovery and GC-quarantine pass.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PublicationMaintenanceReport {
    expired_attempts: u64,
    quarantined_uploads: u64,
}

impl PublicationMaintenanceReport {
    /// Returns active attempts terminally failed after lease expiry.
    #[must_use]
    pub const fn expired_attempts(self) -> u64 {
        self.expired_attempts
    }

    /// Returns failed unpublished uploads newly placed in quarantine.
    #[must_use]
    pub const fn quarantined_uploads(self) -> u64 {
        self.quarantined_uploads
    }
}

/// Runs one bounded stale-attempt recovery and non-destructive GC pass.
///
/// # Errors
///
/// Returns the `PostgreSQL` lifecycle error that prevented recovery or
/// quarantine. A later pass may safely retry either idempotent operation.
pub async fn maintain_publications(
    client: &Client,
) -> Result<PublicationMaintenanceReport, PublicationAttemptError> {
    let expired_attempts =
        expire_stale_publication_attempts(client, MAX_PUBLICATION_MAINTENANCE_BATCH).await?;
    let quarantined_uploads = u64::try_from(
        quarantine_unpublished_uploads(client, MAX_PUBLICATION_MAINTENANCE_BATCH)
            .await?
            .len(),
    )
    .unwrap_or(u64::MAX);
    record_publication_maintenance("expire_attempt", expired_attempts);
    record_publication_maintenance("quarantine_upload", quarantined_uploads);
    tracing::info!(
        target: "forge::publication",
        expired_attempts,
        quarantined_uploads,
        "publication maintenance completed"
    );
    Ok(PublicationMaintenanceReport {
        expired_attempts,
        quarantined_uploads,
    })
}
