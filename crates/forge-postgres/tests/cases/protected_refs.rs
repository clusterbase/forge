//! Protected-ref policy mutation contracts.

use std::{error::Error, num::NonZeroU16};

use forge_core::{ActorHandle, GitRefName, ProtectedRefPolicy, RepositoryName};
use forge_postgres::{SetProtectedRefCommand, SetProtectedRefError, migrate, set_protected_ref};
use uuid::Uuid;

use crate::{
    changes::{ACTOR_ID, seed_repository},
    support::TestDatabase,
};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

const READER_ID: Uuid = Uuid::from_u128(0x4000_0000_0000_0000_0000_0000_0000_0312);

#[test]
fn protected_ref_updates_are_authorized_idempotent_and_branch_scoped() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(protected_ref_update_contract())
}

async fn protected_ref_update_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(&mut database).await?;
    database
        .client()?
        .execute(
            "UPDATE repository_permissions SET permission = 'write' WHERE actor_id = $1",
            &[&READER_ID],
        )
        .await?;
    let owner = ActorHandle::new("alice".to_owned())?;
    let repository = RepositoryName::new("project".to_owned())?;
    let branch = GitRefName::new("refs/heads/main".to_owned())?;
    let policy = ProtectedRefPolicy::new(
        branch.clone(),
        NonZeroU16::new(2).ok_or("approvals must be positive")?,
    )?;
    let key = Uuid::new_v4();
    let command = SetProtectedRefCommand {
        actor_id: ACTOR_ID,
        idempotency_key: key,
        owner: &owner,
        repository: &repository,
        ref_name: &branch,
        required_approvals: Some(policy.required_approvals()),
    };

    assert_eq!(
        set_protected_ref(database.client_mut()?, &command).await?,
        Some(policy.clone())
    );
    assert_eq!(
        set_protected_ref(database.client_mut()?, &command).await?,
        Some(policy)
    );
    prove_rejections(&mut database, command).await?;
    prove_removal(&mut database, command).await?;
    let accepted_events = database
        .client()?
        .query_one(
            "SELECT COUNT(*) FROM repository_audit_events \
             WHERE actor_id = $1 AND operation = 'protected.ref.set' \
               AND outcome = 'accepted' AND target = 'refs/heads/main'",
            &[&ACTOR_ID],
        )
        .await?
        .try_get::<_, i64>(0)?;
    assert_eq!(accepted_events, 4);
    let rejected_events = database
        .client()?
        .query(
            "SELECT reason, COUNT(*) FROM repository_audit_events \
             WHERE operation = 'protected.ref.set' AND outcome = 'rejected' \
             GROUP BY reason ORDER BY reason",
            &[],
        )
        .await?
        .into_iter()
        .map(|row| Ok((row.try_get::<_, String>(0)?, row.try_get::<_, i64>(1)?)))
        .collect::<Result<Vec<_>, tokio_postgres::Error>>()?;
    assert_eq!(
        rejected_events,
        [
            ("idempotency_conflict".to_owned(), 1),
            ("non_default_ref".to_owned(), 1),
            ("permission_denied".to_owned(), 2),
            ("ref_not_found".to_owned(), 1),
        ]
    );
    database.close().await
}

async fn prove_rejections(
    database: &mut TestDatabase,
    command: SetProtectedRefCommand<'_>,
) -> TestResult {
    assert!(matches!(
        set_protected_ref(
            database.client_mut()?,
            &SetProtectedRefCommand {
                required_approvals: NonZeroU16::new(3),
                ..command
            },
        )
        .await,
        Err(SetProtectedRefError::IdempotencyConflict)
    ));
    for required_approvals in [NonZeroU16::new(1), None] {
        assert!(matches!(
            set_protected_ref(
                database.client_mut()?,
                &SetProtectedRefCommand {
                    actor_id: READER_ID,
                    idempotency_key: Uuid::new_v4(),
                    required_approvals,
                    ..command
                },
            )
            .await,
            Err(SetProtectedRefError::PermissionDenied)
        ));
    }
    let missing = GitRefName::new("refs/heads/missing".to_owned())?;
    assert!(matches!(
        set_protected_ref(
            database.client_mut()?,
            &SetProtectedRefCommand {
                idempotency_key: Uuid::new_v4(),
                ref_name: &missing,
                ..command
            },
        )
        .await,
        Err(SetProtectedRefError::RefNotFound)
    ));
    let non_default = GitRefName::new("refs/heads/feature/change".to_owned())?;
    assert!(matches!(
        set_protected_ref(
            database.client_mut()?,
            &SetProtectedRefCommand {
                idempotency_key: Uuid::new_v4(),
                ref_name: &non_default,
                ..command
            },
        )
        .await,
        Err(SetProtectedRefError::NonDefaultRef)
    ));
    Ok(())
}

async fn prove_removal(
    database: &mut TestDatabase,
    command: SetProtectedRefCommand<'_>,
) -> TestResult {
    let remove = SetProtectedRefCommand {
        idempotency_key: Uuid::new_v4(),
        required_approvals: None,
        ..command
    };
    assert_eq!(
        set_protected_ref(database.client_mut()?, &remove).await?,
        None
    );
    assert_eq!(
        set_protected_ref(database.client_mut()?, &remove).await?,
        None
    );
    let remaining = database
        .client()?
        .query_one("SELECT COUNT(*) FROM protected_refs", &[])
        .await?
        .try_get::<_, i64>(0)?;
    assert_eq!(remaining, 0);
    Ok(())
}
