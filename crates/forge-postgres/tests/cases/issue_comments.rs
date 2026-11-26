//! Repository issue discussion persistence contracts.

use std::{
    error::Error,
    num::{NonZeroU32, NonZeroU64},
};

use forge_core::{ActorHandle, CollaborationContent, IssueCommentBody, RepositoryName};
use forge_postgres::{
    CreateIssueCommentCommand, CreateIssueCommentError, IssueCommentRecord, ListIssueCommentsError,
    ListIssueCommentsQuery, create_issue, create_issue_comment, list_issue_comments, migrate,
};
use uuid::Uuid;

use crate::{
    issues::{ACTOR_ID, OTHER_ACTOR_ID, seed_repository},
    support::{TestDatabase, assert_accepted_audit_event, assert_rejected_audit_event},
};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

const ISSUE_KEY: Uuid = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0231);
const FIRST_COMMENT_KEY: Uuid = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0232);
const SECOND_COMMENT_KEY: Uuid = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0233);
const CONCURRENT_COMMENT_KEY: Uuid = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0234);

#[test]
fn issue_comments_are_authorized_idempotent_ordered_and_paginated() -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(issue_comment_contract())
}

async fn issue_comment_contract() -> TestResult {
    let mut database = TestDatabase::start(&[]).await?;
    migrate(database.client_mut()?).await?;
    seed_repository(database.client()?).await?;
    let owner = ActorHandle::new("alice".to_owned())?;
    let repository = RepositoryName::new("project".to_owned())?;
    let issue = create_issue(
        database.client_mut()?,
        ACTOR_ID,
        ISSUE_KEY,
        &owner,
        &repository,
        &CollaborationContent::issue("Discuss this".to_owned(), String::new())?,
    )
    .await?;
    let number = NonZeroU64::new(issue.number()).ok_or("issue number must be positive")?;
    let first_body = IssueCommentBody::new("Reader feedback".to_owned())?;
    let first = create_issue_comment(
        database.client_mut()?,
        &CreateIssueCommentCommand {
            actor_id: OTHER_ACTOR_ID,
            idempotency_key: FIRST_COMMENT_KEY,
            owner: &owner,
            repository: &repository,
            issue_number: number,
            body: &first_body,
        },
    )
    .await?;
    assert_accepted_audit_event(database.client()?, "issue.comment.create").await?;
    assert_eq!(first.author().as_str(), "bob");
    assert_eq!(first.body(), &first_body);

    let replay = create_issue_comment(
        database.client_mut()?,
        &CreateIssueCommentCommand {
            actor_id: OTHER_ACTOR_ID,
            idempotency_key: FIRST_COMMENT_KEY,
            owner: &owner,
            repository: &repository,
            issue_number: number,
            body: &first_body,
        },
    )
    .await?;
    assert_eq!(replay.comment_id(), first.comment_id());
    let conflict = create_issue_comment(
        database.client_mut()?,
        &CreateIssueCommentCommand {
            actor_id: OTHER_ACTOR_ID,
            idempotency_key: FIRST_COMMENT_KEY,
            owner: &owner,
            repository: &repository,
            issue_number: number,
            body: &IssueCommentBody::new("Changed feedback".to_owned())?,
        },
    )
    .await;
    assert!(matches!(
        conflict,
        Err(CreateIssueCommentError::IdempotencyConflict)
    ));
    assert_rejected_audit_event(
        database.client()?,
        "issue.comment.create",
        "idempotency_conflict",
    )
    .await?;

    prove_ordering_and_concurrent_replay(&mut database, &owner, &repository, number, &first)
        .await?;
    prove_hidden_issue_comments(&mut database, &owner, &repository, number, &first_body).await?;
    database.close().await
}

async fn prove_ordering_and_concurrent_replay(
    database: &mut TestDatabase,
    owner: &ActorHandle,
    repository: &RepositoryName,
    number: NonZeroU64,
    first: &IssueCommentRecord,
) -> TestResult {
    let second = create_issue_comment(
        database.client_mut()?,
        &CreateIssueCommentCommand {
            actor_id: ACTOR_ID,
            idempotency_key: SECOND_COMMENT_KEY,
            owner,
            repository,
            issue_number: number,
            body: &IssueCommentBody::new("Author reply".to_owned())?,
        },
    )
    .await?;
    let page_size = NonZeroU32::new(1).ok_or("page size must be positive")?;
    let first_page = list_issue_comments(
        database.client()?,
        &ListIssueCommentsQuery {
            actor_id: ACTOR_ID,
            owner,
            repository,
            issue_number: number,
            after: None,
            page_size,
        },
    )
    .await?;
    assert_eq!(first_page.comments().first(), Some(first));
    let second_page = list_issue_comments(
        database.client()?,
        &ListIssueCommentsQuery {
            actor_id: OTHER_ACTOR_ID,
            owner,
            repository,
            issue_number: number,
            after: first_page.next_after(),
            page_size,
        },
    )
    .await?;
    assert_eq!(second_page.comments(), [second]);
    assert!(second_page.next_after().is_none());

    let concurrent_body = IssueCommentBody::new("Concurrent retry".to_owned())?;
    let mut other_client = database.additional_client().await?;
    let other_owner = owner.clone();
    let other_repository = repository.clone();
    let other_body = concurrent_body.clone();
    let right = tokio::spawn(async move {
        create_issue_comment(
            &mut other_client,
            &CreateIssueCommentCommand {
                actor_id: ACTOR_ID,
                idempotency_key: CONCURRENT_COMMENT_KEY,
                owner: &other_owner,
                repository: &other_repository,
                issue_number: number,
                body: &other_body,
            },
        )
        .await
    });
    let left = create_issue_comment(
        database.client_mut()?,
        &CreateIssueCommentCommand {
            actor_id: ACTOR_ID,
            idempotency_key: CONCURRENT_COMMENT_KEY,
            owner,
            repository,
            issue_number: number,
            body: &concurrent_body,
        },
    )
    .await?;
    let right = right.await??;
    assert_eq!(left.comment_id(), right.comment_id());
    Ok(())
}

async fn prove_hidden_issue_comments(
    database: &mut TestDatabase,
    owner: &ActorHandle,
    repository: &RepositoryName,
    number: NonZeroU64,
    first_body: &IssueCommentBody,
) -> TestResult {
    let page_size = NonZeroU32::new(1).ok_or("page size must be positive")?;
    let missing = NonZeroU64::new(99).ok_or("issue number must be positive")?;
    let denied = list_issue_comments(
        database.client()?,
        &ListIssueCommentsQuery {
            actor_id: Uuid::new_v4(),
            owner,
            repository,
            issue_number: number,
            after: None,
            page_size,
        },
    )
    .await;
    assert!(matches!(denied, Err(ListIssueCommentsError::NotFound)));
    let missing = create_issue_comment(
        database.client_mut()?,
        &CreateIssueCommentCommand {
            actor_id: ACTOR_ID,
            idempotency_key: Uuid::new_v4(),
            owner,
            repository,
            issue_number: missing,
            body: first_body,
        },
    )
    .await;
    assert!(matches!(missing, Err(CreateIssueCommentError::NotFound)));
    Ok(())
}
