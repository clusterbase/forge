use std::{error::Error as StdError, fmt};

use sha2::{Digest, Sha256};
use tokio_postgres::{Client, Error};

const CREATE_MIGRATION_TABLE: &str = "
    CREATE TABLE IF NOT EXISTS forge_schema_migrations (
        version BIGINT PRIMARY KEY,
        name TEXT NOT NULL UNIQUE,
        checksum BYTEA NOT NULL CHECK (octet_length(checksum) = 32),
        applied_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP
    )
";

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "publication_state",
        sql: include_str!("../migrations/0001_publication_state.sql"),
    },
    Migration {
        version: 2,
        name: "empty_object_locations",
        sql: include_str!("../migrations/0002_empty_object_locations.sql"),
    },
    Migration {
        version: 3,
        name: "publication_leases",
        sql: include_str!("../migrations/0003_publication_leases.sql"),
    },
    Migration {
        version: 4,
        name: "repository_access",
        sql: include_str!("../migrations/0004_repository_access.sql"),
    },
    Migration {
        version: 5,
        name: "repository_default_ref",
        sql: include_str!("../migrations/0005_repository_default_ref.sql"),
    },
    Migration {
        version: 6,
        name: "repository_creation_requests",
        sql: include_str!("../migrations/0006_repository_creation_requests.sql"),
    },
    Migration {
        version: 7,
        name: "hydra_identities",
        sql: include_str!("../migrations/0007_hydra_identities.sql"),
    },
    Migration {
        version: 8,
        name: "atomic_ref_updates",
        sql: include_str!("../migrations/0008_atomic_ref_updates.sql"),
    },
    Migration {
        version: 9,
        name: "publication_receipts",
        sql: include_str!("../migrations/0009_publication_receipts.sql"),
    },
    Migration {
        version: 10,
        name: "repository_identity",
        sql: include_str!("../migrations/0010_repository_identity.sql"),
    },
    Migration {
        version: 11,
        name: "repository_credentials",
        sql: include_str!("../migrations/0011_repository_credentials.sql"),
    },
    Migration {
        version: 12,
        name: "repository_listing",
        sql: include_str!("../migrations/0012_repository_listing.sql"),
    },
    Migration {
        version: 13,
        name: "issues",
        sql: include_str!("../migrations/0013_issues.sql"),
    },
    Migration {
        version: 14,
        name: "changes",
        sql: include_str!("../migrations/0014_changes.sql"),
    },
    Migration {
        version: 15,
        name: "branch_listing_index",
        sql: include_str!("../migrations/0015_branch_listing_index.sql"),
    },
    Migration {
        version: 16,
        name: "issue_comments",
        sql: include_str!("../migrations/0016_issue_comments.sql"),
    },
    Migration {
        version: 17,
        name: "change_head_tracking",
        sql: include_str!("../migrations/0017_change_head_tracking.sql"),
    },
    Migration {
        version: 18,
        name: "change_landings",
        sql: include_str!("../migrations/0018_change_landings.sql"),
    },
    Migration {
        version: 19,
        name: "change_dependencies",
        sql: include_str!("../migrations/0019_change_dependencies.sql"),
    },
    Migration {
        version: 20,
        name: "change_reviews",
        sql: include_str!("../migrations/0020_change_reviews.sql"),
    },
    Migration {
        version: 21,
        name: "change_slices",
        sql: include_str!("../migrations/0021_change_slices.sql"),
    },
    Migration {
        version: 22,
        name: "protected_refs",
        sql: include_str!("../migrations/0022_protected_refs.sql"),
    },
    Migration {
        version: 23,
        name: "protected_ref_updates",
        sql: include_str!("../migrations/0023_protected_ref_updates.sql"),
    },
    Migration {
        version: 24,
        name: "repository_audit_events",
        sql: include_str!("../migrations/0024_repository_audit_events.sql"),
    },
    Migration {
        version: 25,
        name: "repository_import_staging",
        sql: include_str!("../migrations/0025_repository_import_staging.sql"),
    },
    Migration {
        version: 26,
        name: "ref_deletion",
        sql: include_str!("../migrations/0026_ref_deletion.sql"),
    },
    Migration {
        version: 27,
        name: "publication_receipt_ref_transition",
        sql: include_str!("../migrations/0027_publication_receipt_ref_transition.sql"),
    },
    Migration {
        version: 28,
        name: "issue_state_changes",
        sql: include_str!("../migrations/0028_issue_state_changes.sql"),
    },
    Migration {
        version: 29,
        name: "change_state_changes",
        sql: include_str!("../migrations/0029_change_state_changes.sql"),
    },
    Migration {
        version: 30,
        name: "landing_commit",
        sql: include_str!("../migrations/0030_landing_commit.sql"),
    },
    Migration {
        version: 31,
        name: "actor_repository_paths",
        sql: include_str!("../migrations/0031_actor_repository_paths.sql"),
    },
    Migration {
        version: 32,
        name: "organization_namespaces",
        sql: include_str!("../migrations/0032_organization_namespaces.sql"),
    },
    Migration {
        version: 33,
        name: "identity_issuer",
        sql: include_str!("../migrations/0033_identity_issuer.sql"),
    },
];

struct Migration {
    version: i64,
    name: &'static str,
    sql: &'static str,
}

/// Failure to apply or validate the embedded database migrations.
#[derive(Debug)]
pub enum MigrationError {
    /// `PostgreSQL` rejected a migration operation.
    Database(Error),
    /// An applied version's name or checksum differs from this binary.
    Drift {
        /// The migration version whose recorded identity no longer matches.
        version: i64,
    },
}

impl fmt::Display for MigrationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(error) => error.fmt(formatter),
            Self::Drift { version } => {
                write!(
                    formatter,
                    "applied migration {version} differs from this binary"
                )
            }
        }
    }
}

impl StdError for MigrationError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            Self::Drift { .. } => None,
        }
    }
}

impl From<Error> for MigrationError {
    fn from(error: Error) -> Self {
        Self::Database(error)
    }
}

pub(crate) async fn apply(client: &mut Client) -> Result<(), MigrationError> {
    let transaction = client.transaction().await?;
    transaction
        .batch_execute("SELECT pg_advisory_xact_lock(727367101)")
        .await?;
    transaction.batch_execute(CREATE_MIGRATION_TABLE).await?;

    let applied_versions = transaction
        .query("SELECT version FROM forge_schema_migrations", &[])
        .await?;
    for applied in applied_versions {
        let version = applied.try_get(0)?;
        if !MIGRATIONS
            .iter()
            .any(|migration| migration.version == version)
        {
            return Err(MigrationError::Drift { version });
        }
    }

    for migration in MIGRATIONS {
        let checksum = Sha256::digest(migration.sql.as_bytes());
        let applied = transaction
            .query_opt(
                "SELECT name, checksum FROM forge_schema_migrations WHERE version = $1",
                &[&migration.version],
            )
            .await?;
        if let Some(applied) = applied {
            let name: &str = applied.try_get(0)?;
            let stored_checksum: &[u8] = applied.try_get(1)?;
            if name != migration.name || stored_checksum != checksum.as_slice() {
                return Err(MigrationError::Drift {
                    version: migration.version,
                });
            }
        } else {
            transaction.batch_execute(migration.sql).await?;
            transaction
                .execute(
                    "INSERT INTO forge_schema_migrations (version, name, checksum) \
                     VALUES ($1, $2, $3)",
                    &[&migration.version, &migration.name, &checksum.as_slice()],
                )
                .await?;
        }
    }

    transaction.commit().await.map_err(Into::into)
}
