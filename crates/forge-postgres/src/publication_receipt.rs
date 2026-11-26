use std::{error::Error as StdError, fmt};

use forge_core::{GitObjectId, GitRefName};
use tokio_postgres::{Client, Error, Transaction};
use uuid::Uuid;

use crate::{PublicationError, PublishRefUpdate};

pub(crate) async fn record_publication_receipt(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    receipt_id: Uuid,
    generation: i64,
    actor_id: Uuid,
    updates: &[PublishRefUpdate],
) -> Result<(), PublicationError> {
    transaction
        .execute(
            "INSERT INTO publication_receipts \
             (repository_id, generation, publication_attempt_id, actor_id) \
             VALUES ($1, $2, $3, $4)",
            &[&repository_id, &generation, &receipt_id, &actor_id],
        )
        .await?;
    let names = updates
        .iter()
        .map(|update| update.ref_name.as_str())
        .collect::<Vec<_>>();
    let previous = updates
        .iter()
        .map(|update| {
            update
                .expected_object_id
                .as_ref()
                .map(|id| id.as_bytes().as_slice())
        })
        .collect::<Vec<_>>();
    let new = updates
        .iter()
        .map(|update| {
            update
                .new_object_id
                .as_ref()
                .map(|id| id.as_bytes().as_slice())
        })
        .collect::<Vec<_>>();
    transaction
        .execute(
            "INSERT INTO publication_receipt_refs \
             (repository_id, publication_attempt_id, name, previous_object_id, new_object_id) \
             SELECT $1, $2, result.name, result.previous_object_id, result.new_object_id \
             FROM UNNEST($3::text[], $4::bytea[], $5::bytea[]) \
             AS result(name, previous_object_id, new_object_id)",
            &[&repository_id, &receipt_id, &names, &previous, &new],
        )
        .await?;
    Ok(())
}

/// One accepted ref result recorded with a publication.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublicationReceiptRef {
    ref_name: GitRefName,
    previous_object_id: Option<GitObjectId>,
    new_object_id: Option<GitObjectId>,
}

impl PublicationReceiptRef {
    /// Returns the updated ref name.
    #[must_use]
    pub const fn ref_name(&self) -> &GitRefName {
        &self.ref_name
    }

    /// Returns the object ID visible before publication, if the ref existed.
    #[must_use]
    pub const fn previous_object_id(&self) -> Option<GitObjectId> {
        self.previous_object_id
    }

    /// Returns the object ID made visible by publication, or `None` when deleted.
    #[must_use]
    pub const fn new_object_id(&self) -> Option<GitObjectId> {
        self.new_object_id
    }
}

/// Durable authenticated record of one accepted Git push.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublicationReceiptRecord {
    repository_id: Uuid,
    receipt_id: Uuid,
    generation: i64,
    actor_id: Uuid,
    published_at_unix_seconds: i64,
    refs: Vec<PublicationReceiptRef>,
}

impl PublicationReceiptRecord {
    /// Returns the repository that accepted the push.
    #[must_use]
    pub const fn repository_id(&self) -> Uuid {
        self.repository_id
    }

    /// Returns the publication-attempt identity used as the receipt ID.
    #[must_use]
    pub const fn receipt_id(&self) -> Uuid {
        self.receipt_id
    }

    /// Returns the committed repository generation.
    #[must_use]
    pub const fn generation(&self) -> i64 {
        self.generation
    }

    /// Returns the actor authenticated for the push.
    #[must_use]
    pub const fn actor_id(&self) -> Uuid {
        self.actor_id
    }

    /// Returns the `PostgreSQL` publication time as Unix seconds.
    #[must_use]
    pub const fn published_at_unix_seconds(&self) -> i64 {
        self.published_at_unix_seconds
    }

    /// Returns accepted ref results ordered by canonical ref name.
    #[must_use]
    pub fn refs(&self) -> &[PublicationReceiptRef] {
        &self.refs
    }
}

/// Failure to read a durable publication receipt.
#[derive(Debug)]
pub enum PublicationReceiptError {
    /// `PostgreSQL` rejected the lookup.
    Database(Error),
    /// Stored receipt metadata violated Forge's domain invariants.
    InvalidStoredMetadata,
}

impl fmt::Display for PublicationReceiptError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(error) => error.fmt(formatter),
            Self::InvalidStoredMetadata => formatter.write_str("invalid publication receipt row"),
        }
    }
}

impl StdError for PublicationReceiptError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            Self::InvalidStoredMetadata => None,
        }
    }
}

impl From<Error> for PublicationReceiptError {
    fn from(error: Error) -> Self {
        Self::Database(error)
    }
}

/// Finds one repository-scoped accepted publication receipt.
///
/// # Errors
///
/// Returns an error when `PostgreSQL` rejects the query or stored Git metadata is invalid.
pub async fn find_publication_receipt(
    client: &Client,
    repository_id: Uuid,
    receipt_id: Uuid,
) -> Result<Option<PublicationReceiptRecord>, PublicationReceiptError> {
    let rows = client
        .query(
            "SELECT receipt.generation, receipt.actor_id, \
                    EXTRACT(EPOCH FROM receipt.published_at)::bigint, \
                    result.name, result.previous_object_id, result.new_object_id \
             FROM publication_receipts AS receipt \
             JOIN publication_receipt_refs AS result \
               ON result.repository_id = receipt.repository_id \
              AND result.publication_attempt_id = receipt.publication_attempt_id \
             WHERE receipt.repository_id = $1 AND receipt.publication_attempt_id = $2 \
             ORDER BY result.name",
            &[&repository_id, &receipt_id],
        )
        .await?;
    let Some(first) = rows.first() else {
        return Ok(None);
    };
    let generation = first.try_get(0)?;
    let actor_id = first.try_get(1)?;
    let published_at_unix_seconds = first.try_get(2)?;
    let refs = rows
        .into_iter()
        .map(|row| {
            let name: String = row.try_get(3)?;
            let previous: Option<&[u8]> = row.try_get(4)?;
            let new: Option<&[u8]> = row.try_get(5)?;
            Ok(PublicationReceiptRef {
                ref_name: GitRefName::new(name)
                    .map_err(|_| PublicationReceiptError::InvalidStoredMetadata)?,
                previous_object_id: previous.map(parse_object_id).transpose()?,
                new_object_id: new.map(parse_object_id).transpose()?,
            })
        })
        .collect::<Result<Vec<_>, PublicationReceiptError>>()?;
    Ok(Some(PublicationReceiptRecord {
        repository_id,
        receipt_id,
        generation,
        actor_id,
        published_at_unix_seconds,
        refs,
    }))
}

fn parse_object_id(bytes: &[u8]) -> Result<GitObjectId, PublicationReceiptError> {
    bytes
        .try_into()
        .map(GitObjectId::from_sha1)
        .map_err(|_| PublicationReceiptError::InvalidStoredMetadata)
}
