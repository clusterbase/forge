use std::{error::Error as StdError, fmt};

use forge_core::{
    ActorHandle, ActorHandleError, ActorKind, GitRefName, RepositoryName, RepositoryPermission,
};
use tokio_postgres::{Client, Transaction};
use uuid::Uuid;

use crate::audit_history::{
    AcceptedRepositoryAudit, RejectedOwnedRepositoryAudit, RejectedRepositoryIdAudit,
    record_accepted_audit_event, record_rejected_audit_event_by_id,
    record_rejected_owned_repository_event,
};

/// Repository returned by an authenticated idempotent creation command.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CreatedRepository {
    repository_id: Uuid,
    default_ref_name: GitRefName,
    owner: ActorHandle,
    name: RepositoryName,
}

impl CreatedRepository {
    /// Returns the repository's durable identifier.
    #[must_use]
    pub const fn repository_id(&self) -> Uuid {
        self.repository_id
    }

    /// Returns the repository's canonical default ref.
    #[must_use]
    pub const fn default_ref_name(&self) -> &GitRefName {
        &self.default_ref_name
    }

    /// Returns the canonical handle of the repository owner.
    #[must_use]
    pub const fn owner(&self) -> &ActorHandle {
        &self.owner
    }

    /// Returns the canonical repository name within its owner.
    #[must_use]
    pub const fn name(&self) -> &RepositoryName {
        &self.name
    }
}

/// Failure to create or idempotently replay a repository command.
#[derive(Debug)]
pub enum CreateRepositoryError {
    /// The same idempotency key was previously used with different input.
    IdempotencyConflict,
    /// The authenticated owner already has a repository with this name.
    NameConflict,
    /// The default ref is not a branch ref.
    InvalidDefaultRef,
    /// The repository owner stored in `PostgreSQL` is not canonical.
    InvalidOwner(ActorHandleError),
    /// `PostgreSQL` rejected the operation.
    Database(tokio_postgres::Error),
}

impl fmt::Display for CreateRepositoryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IdempotencyConflict => {
                formatter.write_str("idempotency key was already used with different input")
            }
            Self::NameConflict => formatter.write_str("repository name is already in use"),
            Self::InvalidDefaultRef => formatter.write_str("default ref must name a branch"),
            Self::InvalidOwner(error) => error.fmt(formatter),
            Self::Database(error) => error.fmt(formatter),
        }
    }
}

impl StdError for CreateRepositoryError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            Self::InvalidOwner(error) => Some(error),
            Self::IdempotencyConflict | Self::NameConflict | Self::InvalidDefaultRef => None,
        }
    }
}

impl From<tokio_postgres::Error> for CreateRepositoryError {
    fn from(error: tokio_postgres::Error) -> Self {
        Self::Database(error)
    }
}

/// Creates one repository for an authenticated actor with creator write access.
///
/// Replaying the same actor-scoped idempotency key with the same default ref
/// and repository name returns the original repository. Reusing it with
/// different input fails.
///
/// # Errors
///
/// Returns a typed conflict for mismatched replay input, rejects non-branch
/// defaults, and otherwise returns the database error that aborted the atomic
/// creation transaction.
pub async fn create_repository(
    client: &mut Client,
    actor_id: Uuid,
    idempotency_key: Uuid,
    name: &RepositoryName,
    default_ref_name: &GitRefName,
) -> Result<CreatedRepository, CreateRepositoryError> {
    create_owned_repository(
        client,
        actor_id,
        actor_id,
        idempotency_key,
        name,
        default_ref_name,
    )
    .await
}

/// Creates a repository in a previously authorized namespace, recording the individual actor.
///
/// # Errors
/// Returns a conflict if an idempotent replay names another owner, branch or repository.
pub async fn create_owned_repository(
    client: &mut Client,
    actor_id: Uuid,
    owner_id: Uuid,
    idempotency_key: Uuid,
    name: &RepositoryName,
    default_ref_name: &GitRefName,
) -> Result<CreatedRepository, CreateRepositoryError> {
    let result = execute_create_repository(
        client,
        actor_id,
        owner_id,
        idempotency_key,
        name,
        default_ref_name,
    )
    .await;
    if let Err(error) = &result
        && let Some(reason) = create_repository_rejection_reason(error)
    {
        record_rejected_owned_repository_event(
            client,
            &RejectedOwnedRepositoryAudit {
                owner_id,
                actor_id,
                repository: name,
                operation: forge_core::RepositoryAuditOperation::CreateRepository,
                target: name.as_str(),
                reason,
                idempotency_key: Some(idempotency_key),
            },
        )
        .await?;
    }
    result
}

async fn execute_create_repository(
    client: &mut Client,
    actor_id: Uuid,
    owner_id: Uuid,
    idempotency_key: Uuid,
    name: &RepositoryName,
    default_ref_name: &GitRefName,
) -> Result<CreatedRepository, CreateRepositoryError> {
    if !default_ref_name.as_str().starts_with("refs/heads/") {
        return Err(CreateRepositoryError::InvalidDefaultRef);
    }
    let transaction = client.transaction().await?;
    let candidate_repository_id = Uuid::new_v4();
    let owner: String = transaction
        .query_one("SELECT handle FROM actors WHERE id = $1", &[&owner_id])
        .await?
        .try_get(0)?;
    let owner = ActorHandle::new(owner).map_err(CreateRepositoryError::InvalidOwner)?;
    let inserted = transaction
        .query_opt(
            "INSERT INTO repository_creation_requests (\
                actor_id, idempotency_key, repository_id, default_ref_name, repository_name\
             ) VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (actor_id, idempotency_key) DO NOTHING \
             RETURNING repository_id",
            &[
                &actor_id,
                &idempotency_key,
                &candidate_repository_id,
                &default_ref_name.as_str(),
                &name.as_str(),
            ],
        )
        .await?;

    let created = if inserted.is_some() {
        insert_repository_record(
            &transaction,
            candidate_repository_id,
            owner_id,
            name,
            default_ref_name,
        )
        .await?;
        transaction
            .execute(
                "INSERT INTO repository_permissions (repository_id, actor_id, permission) \
                 VALUES ($1, $2, 'write')",
                &[&candidate_repository_id, &owner_id],
            )
            .await?;
        CreatedRepository {
            repository_id: candidate_repository_id,
            default_ref_name: default_ref_name.clone(),
            owner,
            name: name.clone(),
        }
    } else {
        let existing = transaction
            .query_one(
                "SELECT request.repository_id, request.default_ref_name, request.repository_name, repository.owner_actor_id \
                 FROM repository_creation_requests AS request JOIN repositories AS repository ON repository.id=request.repository_id \
                 WHERE actor_id = $1 AND idempotency_key = $2",
                &[&actor_id, &idempotency_key],
            )
            .await?;
        let existing_default: &str = existing.try_get(1)?;
        let existing_name: &str = existing.try_get(2)?;
        if existing.try_get::<_, Uuid>(3)? != owner_id
            || existing_default != default_ref_name.as_str()
            || existing_name != name.as_str()
        {
            return Err(CreateRepositoryError::IdempotencyConflict);
        }
        CreatedRepository {
            repository_id: existing.try_get(0)?,
            default_ref_name: default_ref_name.clone(),
            owner,
            name: name.clone(),
        }
    };
    audit_repository_creation(&transaction, actor_id, idempotency_key, &created).await?;
    transaction.commit().await?;
    Ok(created)
}

const fn create_repository_rejection_reason(error: &CreateRepositoryError) -> Option<&'static str> {
    match error {
        CreateRepositoryError::IdempotencyConflict => Some("idempotency_conflict"),
        CreateRepositoryError::NameConflict => Some("name_conflict"),
        CreateRepositoryError::InvalidDefaultRef => Some("invalid_default_ref"),
        CreateRepositoryError::InvalidOwner(_) | CreateRepositoryError::Database(_) => None,
    }
}

async fn audit_repository_creation(
    transaction: &Transaction<'_>,
    actor_id: Uuid,
    idempotency_key: Uuid,
    created: &CreatedRepository,
) -> Result<(), tokio_postgres::Error> {
    record_accepted_audit_event(
        transaction,
        &AcceptedRepositoryAudit {
            repository_id: created.repository_id(),
            actor_id,
            operation: forge_core::RepositoryAuditOperation::CreateRepository,
            target: &format!("{}/{}", created.owner().as_str(), created.name().as_str()),
            idempotency_key: Some(idempotency_key),
        },
    )
    .await
}

async fn insert_repository_record(
    transaction: &Transaction<'_>,
    repository_id: Uuid,
    actor_id: Uuid,
    name: &RepositoryName,
    default_ref_name: &GitRefName,
) -> Result<(), CreateRepositoryError> {
    let insertion = transaction
        .execute(
            "INSERT INTO repositories (\
                id, object_format, default_ref_name, owner_actor_id, name\
             ) VALUES ($1, 'sha1', $2, $3, $4)",
            &[
                &repository_id,
                &default_ref_name.as_str(),
                &actor_id,
                &name.as_str(),
            ],
        )
        .await;
    if let Err(error) = insertion {
        if error
            .as_db_error()
            .and_then(tokio_postgres::error::DbError::constraint)
            == Some("repositories_owner_name_key")
        {
            return Err(CreateRepositoryError::NameConflict);
        }
        return Err(error.into());
    }
    Ok(())
}

/// Resolves one canonical owner/name repository identity.
///
/// # Errors
///
/// Returns the database error that prevented the lookup.
pub async fn find_repository_by_owner_name(
    client: &Client,
    owner: &ActorHandle,
    name: &RepositoryName,
) -> Result<Option<Uuid>, tokio_postgres::Error> {
    client
        .query_opt(
            "SELECT repository.id \
             FROM repositories AS repository \
             JOIN actor_repository_paths AS owner ON owner.id = repository.owner_actor_id \
             WHERE owner.handle = $1 AND repository.name = $2",
            &[&owner.as_str(), &name.as_str()],
        )
        .await?
        .map(|row| row.try_get(0))
        .transpose()
}

/// Issues one short-lived opaque Git credential for an authorized actor and repository.
///
/// # Errors
///
/// Returns the database error that prevented issuance.
pub async fn issue_git_credential(
    client: &mut Client,
    actor_id: Uuid,
    repository_id: Uuid,
    token_digest: [u8; 32],
    expires_at: i64,
) -> Result<Option<i64>, tokio_postgres::Error> {
    issue_scoped_git_credential(
        client,
        actor_id,
        actor_id,
        repository_id,
        token_digest,
        expires_at,
    )
    .await
}

/// Issues an actor-attributed credential using the authorized repository namespace's grant.
///
/// # Errors
/// Returns the underlying database error on failure.
pub async fn issue_scoped_git_credential(
    client: &mut Client,
    actor_id: Uuid,
    grant_actor: Uuid,
    repository_id: Uuid,
    token_digest: [u8; 32],
    expires_at: i64,
) -> Result<Option<i64>, tokio_postgres::Error> {
    let transaction = client.transaction().await?;
    transaction
        .execute(
            "DELETE FROM credentials \
             WHERE repository_id = $1 AND actor_id = $2 \
               AND (expires_at <= CURRENT_TIMESTAMP OR revoked_at IS NOT NULL)",
            &[&repository_id, &actor_id],
        )
        .await?;
    let issued = transaction
        .query_opt(
            "INSERT INTO credentials \
             (id, actor_id, repository_id, token_digest, expires_at) \
             SELECT $1, $2, $3, $4, LEAST(CURRENT_TIMESTAMP + INTERVAL '15 minutes', TO_TIMESTAMP($5::bigint::double precision)) \
             FROM repository_permissions \
             WHERE repository_id = $3 AND actor_id = $6 AND TO_TIMESTAMP($5::bigint::double precision) > CURRENT_TIMESTAMP \
             RETURNING EXTRACT(EPOCH FROM expires_at)::BIGINT",
            &[
                &Uuid::new_v4(),
                &actor_id,
                &repository_id,
                &token_digest.as_slice(),
                &expires_at,
                &grant_actor,
            ],
        )
        .await?
        .map(|row| row.try_get(0))
        .transpose()?;
    if issued.is_some() {
        record_accepted_audit_event(
            &transaction,
            &AcceptedRepositoryAudit {
                repository_id,
                actor_id,
                operation: forge_core::RepositoryAuditOperation::IssueGitCredential,
                target: "git",
                idempotency_key: None,
            },
        )
        .await?;
    } else {
        record_rejected_audit_event_by_id(
            &transaction,
            &RejectedRepositoryIdAudit {
                repository_id,
                actor_id,
                operation: forge_core::RepositoryAuditOperation::IssueGitCredential,
                target: "git",
                reason: "permission_denied",
                idempotency_key: None,
            },
        )
        .await?;
    }
    transaction.commit().await?;
    Ok(issued)
}

/// Actor and effective permission established for one repository request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RepositoryAuthorization {
    actor_id: Uuid,
    actor_kind: ActorKind,
    permission: RepositoryPermission,
}

impl RepositoryAuthorization {
    /// Returns the authenticated actor's durable identifier.
    #[must_use]
    pub const fn actor_id(self) -> Uuid {
        self.actor_id
    }

    /// Returns whether the actor is a human or service.
    #[must_use]
    pub const fn actor_kind(self) -> ActorKind {
        self.actor_kind
    }

    /// Returns the effective repository permission.
    #[must_use]
    pub const fn permission(self) -> RepositoryPermission {
        self.permission
    }
}

/// Authorizes a credential digest for one repository operation.
///
/// # Errors
///
/// Returns the database error that prevented authorization.
pub async fn authorize_repository(
    client: &Client,
    repository_id: Uuid,
    credential_digest: [u8; 32],
    required: RepositoryPermission,
) -> Result<Option<RepositoryAuthorization>, tokio_postgres::Error> {
    let required = match required {
        RepositoryPermission::Read => "read",
        RepositoryPermission::Write => "write",
    };
    let row = client
        .query_opt(
            "SELECT actor.id, actor.kind = 'human', permission.permission = 'write' \
             FROM credentials AS credential \
             JOIN actors AS actor ON actor.id = credential.actor_id \
             JOIN repository_permissions AS permission \
               ON permission.actor_id = actor.id AND permission.repository_id = $1 \
             WHERE credential.token_digest = $2 \
               AND credential.repository_id = $1 \
               AND credential.expires_at > CURRENT_TIMESTAMP \
               AND credential.revoked_at IS NULL \
               AND ($3 = 'read' OR permission.permission = 'write')",
            &[&repository_id, &credential_digest.as_slice(), &required],
        )
        .await?;

    row.map(|row| {
        let actor_kind = if row.try_get(1)? {
            ActorKind::Human
        } else {
            ActorKind::Service
        };
        let permission = if row.try_get(2)? {
            RepositoryPermission::Write
        } else {
            RepositoryPermission::Read
        };
        Ok(RepositoryAuthorization {
            actor_id: row.try_get(0)?,
            actor_kind,
            permission,
        })
    })
    .transpose()
}

/// Resolves a verified Hydra subject to its explicitly provisioned Forge actor.
///
/// # Errors
///
/// Returns the database error that prevented the identity lookup.
pub async fn find_hydra_actor(
    client: &Client,
    subject: &str,
) -> Result<Option<Uuid>, tokio_postgres::Error> {
    client
        .query_opt(
            "SELECT actor_id FROM hydra_identities WHERE subject = $1",
            &[&subject],
        )
        .await?
        .map(|row| row.try_get(0))
        .transpose()
}

/// Authorizes an already authenticated actor for one repository operation.
///
/// # Errors
///
/// Returns the database error that prevented authorization.
pub async fn authorize_actor_repository(
    client: &Client,
    repository_id: Uuid,
    actor_id: Uuid,
    required: RepositoryPermission,
) -> Result<Option<RepositoryAuthorization>, tokio_postgres::Error> {
    let required = match required {
        RepositoryPermission::Read => "read",
        RepositoryPermission::Write => "write",
    };
    let row = client
        .query_opt(
            "SELECT actor.kind = 'human', permission.permission = 'write' \
             FROM actors AS actor \
             JOIN repository_permissions AS permission \
               ON permission.actor_id = actor.id AND permission.repository_id = $1 \
             WHERE actor.id = $2 \
               AND ($3 = 'read' OR permission.permission = 'write')",
            &[&repository_id, &actor_id, &required],
        )
        .await?;
    row.map(|row| {
        let actor_kind = if row.try_get(0)? {
            ActorKind::Human
        } else {
            ActorKind::Service
        };
        let permission = if row.try_get(1)? {
            RepositoryPermission::Write
        } else {
            RepositoryPermission::Read
        };
        Ok(RepositoryAuthorization {
            actor_id,
            actor_kind,
            permission,
        })
    })
    .transpose()
}

/// Locks an authorized repository before changing its collaboration relationships.
pub(crate) async fn lock_writable_repository(
    transaction: &Transaction<'_>,
    actor_id: Uuid,
    owner: &ActorHandle,
    repository: &RepositoryName,
) -> Result<Option<Uuid>, tokio_postgres::Error> {
    transaction
        .query_opt(
            "SELECT repository.id FROM repositories AS repository \
             JOIN actor_repository_paths AS owner ON owner.id = repository.owner_actor_id \
             JOIN repository_permissions AS permission \
               ON permission.repository_id = repository.id AND permission.actor_id = $1 \
             WHERE owner.handle = $2 AND repository.name = $3 \
               AND permission.permission = 'write' FOR UPDATE OF repository",
            &[&actor_id, &owner.as_str(), &repository.as_str()],
        )
        .await?
        .map(|row| row.try_get(0))
        .transpose()
}
