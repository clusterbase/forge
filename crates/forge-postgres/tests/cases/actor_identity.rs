use forge_core::ActorHandle;
use forge_postgres::{SetActorHandleError, find_hydra_actor, set_hydra_actor_handle};

use super::{TestResult, support::TestDatabase};

#[test]
fn authenticated_subject_claims_and_renames_one_durable_actor() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(actor_handle_contract())
}

async fn actor_handle_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    forge_postgres::migrate(database.client_mut()?).await?;
    let issuer = "https://example.test/realms/forge";
    assert!(forge_postgres::bind_identity_issuer(database.client()?, issuer).await?);
    assert!(forge_postgres::bind_identity_issuer(database.client()?, issuer).await?);
    assert!(!forge_postgres::bind_identity_issuer(database.client()?, "https://other.test").await?);
    let subject = "cluster-user-handle-test";
    let initial = ActorHandle::new("pete".to_owned())?;
    let renamed = ActorHandle::new("peteskiis".to_owned())?;

    let actor = set_hydra_actor_handle(database.client_mut()?, subject, &initial).await?;
    let replay = set_hydra_actor_handle(database.client_mut()?, subject, &initial).await?;
    assert_eq!(replay, actor);

    let updated = set_hydra_actor_handle(database.client_mut()?, subject, &renamed).await?;
    assert_eq!(updated.actor_id(), actor.actor_id());
    assert_eq!(updated.handle(), &renamed);
    assert_eq!(
        find_hydra_actor(database.client()?, subject).await?,
        Some(actor.actor_id())
    );

    let collision =
        set_hydra_actor_handle(database.client_mut()?, "another-cluster-user", &renamed).await;
    assert!(matches!(collision, Err(SetActorHandleError::HandleTaken)));
    assert_eq!(
        find_hydra_actor(database.client()?, "another-cluster-user").await?,
        None
    );

    database.close().await
}
