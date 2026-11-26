use std::{error::Error, time::Duration};

use forge_protocol::v1::{
    CheckRepositoryResponse, CreateRepositoryResponse, ListRepositoryAuditEventsRequest,
    Repository, RepositoryPermission, repository_service_client::RepositoryServiceClient,
};
use tonic::{Code, Request, metadata::MetadataValue};
use uuid::Uuid;

pub(super) fn repository_matches_creation(listed: &Repository, created: &CreateRepositoryResponse) {
    assert_eq!(listed.repository_id, created.repository_id);
    assert_eq!(listed.owner, created.owner);
    assert_eq!(listed.name, created.name);
    assert_eq!(listed.default_ref_name, created.default_ref_name);
    assert_eq!(listed.permission, RepositoryPermission::Write as i32);
    assert!(listed.default_head.is_none());
}

pub(super) fn integrity_is_empty(report: &CheckRepositoryResponse, repository_id: Uuid) {
    assert_eq!(report.repository_id, repository_id.to_string());
    assert_eq!(report.ref_count, 0);
    assert_eq!(report.object_count, 0);
    assert_eq!(report.object_bytes, 0);
    assert!(!report.cache_refresh_attempted);
}

pub(super) async fn audit_history_is_bounded_and_authorized(
    client: &mut RepositoryServiceClient<tonic::transport::Channel>,
    token: &str,
    read_only_token: &str,
    unauthorized_token: &str,
    repository_id: Uuid,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let first = client
        .list_repository_audit_events(audit_request(token, 1, "")?)
        .await?
        .into_inner();
    assert_eq!(first.events.len(), 1);
    assert!(!first.next_page_token.is_empty());
    let event = &first.events[0];
    assert_eq!(event.repository_id, repository_id.to_string());
    assert_eq!(event.actor_id, super::ACTOR_ID.to_string());
    assert_eq!(event.actor, "creator");
    assert_eq!(event.operation, "git.credential.issue");
    assert_eq!(event.outcome, "accepted");
    assert_eq!(event.target, "git");
    assert!(event.reason.is_none());
    assert!(event.idempotency_key.is_none());

    let second = client
        .list_repository_audit_events(audit_request(token, 1, &first.next_page_token)?)
        .await?
        .into_inner();
    assert_eq!(second.events.len(), 1);
    assert!(!second.next_page_token.is_empty());
    assert!(second.events[0].sequence < event.sequence);
    assert_eq!(second.events[0].operation, "repository.create");
    let expected_key = super::IDEMPOTENCY_KEY.to_string();
    assert_eq!(
        second.events[0].idempotency_key.as_deref(),
        Some(expected_key.as_str())
    );
    let third = client
        .list_repository_audit_events(audit_request(token, 1, &second.next_page_token)?)
        .await?
        .into_inner();
    assert_eq!(third.events.len(), 1);
    assert!(third.next_page_token.is_empty());
    assert!(third.events[0].sequence < second.events[0].sequence);

    let readable = client
        .list_repository_audit_events(audit_request(read_only_token, 50, "")?)
        .await?
        .into_inner();
    assert_eq!(readable.events.len(), 3);
    let Err(error) = client
        .list_repository_audit_events(audit_request(unauthorized_token, 50, "")?)
        .await
    else {
        return Err("audit history was exposed without read access".into());
    };
    assert_eq!(error.code(), Code::NotFound);
    let Err(error) = client
        .list_repository_audit_events(audit_request(token, 50, "not-base64!")?)
        .await
    else {
        return Err("invalid audit cursor was accepted".into());
    };
    assert_eq!(error.code(), Code::InvalidArgument);
    Ok(())
}

pub(super) async fn prove_audit_history(
    client: &mut RepositoryServiceClient<tonic::transport::Channel>,
    issuer: &str,
    token: &str,
    repository_id: Uuid,
) -> Result<(String, String), Box<dyn Error + Send + Sync>> {
    let unauthorized = super::hydra_token_for(
        issuer,
        super::UNAUTHORIZED_SUBJECT,
        crate::support::token::TEST_AUDIENCE,
    )?;
    let read_only = super::hydra_token_for(
        issuer,
        super::READ_ONLY_SUBJECT,
        crate::support::token::TEST_AUDIENCE,
    )?;
    audit_history_is_bounded_and_authorized(
        client,
        token,
        &read_only,
        &unauthorized,
        repository_id,
    )
    .await?;
    Ok((unauthorized, read_only))
}

fn audit_request(
    token: &str,
    page_size: u32,
    page_token: &str,
) -> Result<Request<ListRepositoryAuditEventsRequest>, Box<dyn Error + Send + Sync>> {
    let mut request = Request::new(ListRepositoryAuditEventsRequest {
        owner: "creator".to_owned(),
        name: "project".to_owned(),
        page_size,
        page_token: page_token.to_owned(),
    });
    request.set_timeout(Duration::from_secs(5));
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    Ok(request)
}
