//! Public change-command CLI behavior.

#[path = "support/changes.rs"]
mod change_support;

use std::{error::Error, process::Command, sync::Arc};

use axum::Router;
use base64 as _;
use chrono as _;
use clap as _;
use forge_cli as _;
use forge_core as _;
use forge_objects as _;
use forge_protocol::v1::{
    Change, ChangeIssueRelation, ChangeReview, ChangeReviewDecision, ChangeRevision, ChangeSlice,
    ChangeSliceKind, ChangeState, ChangeSummary, CreateChangeRequest, CreateChangeResponse,
    CreateChangeReviewRequest, CreateChangeReviewResponse, GetChangeRequest, GetChangeResponse,
    ListChangeReviewsRequest, ListChangeReviewsResponse, ListChangesRequest, ListChangesResponse,
    MergeChangeRequest, MergeChangeResponse, SetChangeDependenciesRequest,
    SetChangeDependenciesResponse, SetChangeSlicesRequest, SetChangeSlicesResponse,
    change_service_server::{ChangeService, ChangeServiceServer},
};
use getrandom as _;
use home as _;
use http_body_util as _;
use hyper as _;
use hyper_util as _;
use rustls as _;
use serde as _;
use serde_json as _;
use sha2 as _;
use tempfile as _;
use thiserror as _;
use toml_edit as _;
use tonic::{Request, Response, Status};
use ureq as _;
use url as _;
use uuid as _;
use webbrowser as _;

use change_support::{git, path, require_auth};

#[path = "support/recording_changes.rs"]
mod recording;
use recording::RecordingChangeService;

#[test]
fn change_commands_infer_the_current_repository_and_support_json()
-> Result<(), Box<dyn Error + Send + Sync>> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(change_command_contract())
}

async fn change_command_contract() -> Result<(), Box<dyn Error + Send + Sync>> {
    let service = RecordingChangeService::default();
    let app = Router::new().merge(
        tonic::service::Routes::new(ChangeServiceServer::new(service.clone())).into_axum_router(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move { drop(shutdown_rx.await) })
            .await
    });

    let workspace = tempfile::tempdir()?;
    let repository = workspace.path().join("repository");
    git(&[
        "init",
        "--initial-branch=feature/change",
        path(&repository)?,
    ])?;
    git(&[
        "-C",
        path(&repository)?,
        "remote",
        "add",
        "origin",
        &format!("http://{address}/alice/project.git"),
    ])?;
    let server_origin = format!("http://{address}");

    prove_change_commands(&repository, &server_origin).await?;
    prove_lifecycle_commands(&repository, &server_origin, &service).await?;
    prove_recorded_requests(&service).await;
    let _shutdown_result = shutdown_tx.send(());
    server.await??;
    Ok(())
}

async fn prove_change_commands(
    repository: &std::path::Path,
    server_origin: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let markdown = run_forge(
        repository,
        [
            "change",
            "create",
            "--server",
            server_origin,
            "--title",
            "Ship it",
            "--body",
            "Details",
            "--base",
            "main",
            "--relates",
            "2",
            "--closes",
            "1",
        ],
    )
    .await?;
    assert_success(&markdown, "change create")?;
    assert_eq!(
        String::from_utf8(markdown.stdout)?,
        "# Ship it\n\n- Change: alice/project!1\n- Base: main @ 1111111\n- Head: feature/change @ 2222222\n- Revision: 1\n- Relates: #2\n- Closes: #1\n"
    );

    let json = run_forge(
        repository,
        [
            "change",
            "create",
            "--server",
            server_origin,
            "--title",
            "Ship JSON",
            "--json",
        ],
    )
    .await?;
    assert_success(&json, "change create --json")?;
    let json: serde_json::Value = serde_json::from_slice(&json.stdout)?;
    assert_eq!(json["number"], 1);
    assert_eq!(
        json["revision"]["head_ref_name"],
        "refs/heads/feature/change"
    );
    assert_eq!(json["issue_links"], serde_json::json!([]));

    prove_view_commands(repository, server_origin).await?;
    prove_list_commands(repository, server_origin).await?;
    prove_merge_commands(repository, server_origin).await?;
    prove_stack_commands(repository, server_origin).await?;
    prove_slice_commands(repository, server_origin).await?;
    prove_review_commands(repository, server_origin).await?;

    Ok(())
}

async fn prove_recorded_requests(service: &RecordingChangeService) {
    let recorded = service.creates.lock().await;
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].owner, "alice");
    assert_eq!(recorded[0].repository, "project");
    assert_eq!(recorded[0].base_ref_name, "refs/heads/main");
    assert_eq!(recorded[0].head_ref_name, "refs/heads/feature/change");
    assert_eq!(
        recorded[0].issue_links[0].relation,
        i32::from(ChangeIssueRelation::Relates)
    );
    assert_eq!(
        recorded[0].issue_links[1].relation,
        i32::from(ChangeIssueRelation::Closes)
    );
    assert!(recorded[1].base_ref_name.is_empty());
    drop(recorded);

    let listed = service.lists.lock().await;
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().all(|request| {
        request.owner == "alice"
            && request.repository == "project"
            && request.page_size == 30
            && request.page_token.is_empty()
    }));
    drop(listed);

    let merged = service.merges.lock().await;
    assert_eq!(merged.len(), 2);
    assert_eq!(merged[0].owner, "alice");
    assert_eq!(merged[0].repository, "project");
    assert_eq!(merged[0].number, 1);
    assert_eq!(merged[0].expected_revision_number, 2);
    assert_eq!(merged[1].expected_revision_number, 2);
    assert_eq!(merged[0].idempotency_key, merged[1].idempotency_key);
    drop(merged);

    let stacked = service.stacks.lock().await;
    assert_eq!(stacked.len(), 2);
    assert_eq!(stacked[0].owner, "alice");
    assert_eq!(stacked[0].repository, "project");
    assert_eq!(stacked[0].number, 3);
    assert_eq!(stacked[0].dependency_numbers, [2, 1]);
    assert_eq!(stacked[0].idempotency_key, stacked[1].idempotency_key);
    drop(stacked);

    let slices = service.slices.lock().await;
    assert_eq!(slices.len(), 2);
    assert_eq!(slices[0].parent_number, 1);
    assert_eq!(slices[0].slices[0].number, 2);
    assert_eq!(
        slices[0].slices[0].kind,
        i32::from(ChangeSliceKind::Informational)
    );
    assert_eq!(slices[0].slices[1].number, 3);
    assert_eq!(
        slices[0].slices[1].kind,
        i32::from(ChangeSliceKind::Required)
    );
    assert_eq!(slices[0].idempotency_key, slices[1].idempotency_key);
    drop(slices);

    let reviews = service.reviews.lock().await;
    assert_eq!(reviews.len(), 2);
    assert_eq!(reviews[0].change_number, 1);
    assert_eq!(reviews[0].revision_number, 1);
    assert_eq!(
        reviews[0].decision,
        i32::from(ChangeReviewDecision::Approve)
    );
    assert!(reviews[0].body.is_empty());
    assert_eq!(
        reviews[1].decision,
        i32::from(ChangeReviewDecision::RequestChanges)
    );
    assert_eq!(reviews[1].body, "Needs a regression test");
    drop(reviews);

    let review_lists = service.review_lists.lock().await;
    assert_eq!(review_lists.len(), 3);
    assert!(review_lists.iter().all(|request| {
        request.change_number == 1 && request.page_size == 100 && request.page_token.is_empty()
    }));
    drop(review_lists);
}

async fn prove_review_commands(
    repository: &std::path::Path,
    server_origin: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let approved = run_forge(
        repository,
        [
            "change",
            "review",
            "1",
            "--approve",
            "--revision",
            "1",
            "--server",
            server_origin,
            "--idempotency-key",
            "60000000-0000-0000-0000-000000000213",
        ],
    )
    .await?;
    assert_success(&approved, "change review --approve")?;
    assert_eq!(
        String::from_utf8(approved.stdout)?,
        "Approved alice/project!1 revision 1\n"
    );
    let requested = run_forge(
        repository,
        [
            "change",
            "review",
            "1",
            "--request-changes",
            "--body",
            "Needs a regression test",
            "--server",
            server_origin,
            "--idempotency-key",
            "60000000-0000-0000-0000-000000000214",
        ],
    )
    .await?;
    assert_success(&requested, "change review --request-changes")?;
    assert_eq!(
        String::from_utf8(requested.stdout)?,
        "Requested changes on alice/project!1 revision 2\n"
    );
    let missing_body = run_forge(
        repository,
        [
            "change",
            "review",
            "1",
            "--comment",
            "--server",
            server_origin,
        ],
    )
    .await?;
    assert!(!missing_body.status.success());
    Ok(())
}

async fn prove_stack_commands(
    repository: &std::path::Path,
    server_origin: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let stacked = run_forge(
        repository,
        [
            "change",
            "stack",
            "3",
            "--after",
            "2",
            "--after",
            "1",
            "--server",
            server_origin,
            "--idempotency-key",
            "60000000-0000-0000-0000-000000000212",
        ],
    )
    .await?;
    assert_success(&stacked, "change stack")?;
    assert_eq!(
        String::from_utf8(stacked.stdout)?,
        "Stacked alice/project!3\n- Depends on: !2, !1\n"
    );
    let json = run_forge(
        repository,
        [
            "change",
            "stack",
            "3",
            "--after",
            "2",
            "--after",
            "1",
            "--json",
            "--server",
            server_origin,
            "--idempotency-key",
            "60000000-0000-0000-0000-000000000212",
        ],
    )
    .await?;
    assert_success(&json, "change stack --json")?;
    let json: serde_json::Value = serde_json::from_slice(&json.stdout)?;
    assert_eq!(json["number"], 3);
    assert_eq!(json["dependency_numbers"], serde_json::json!([2, 1]));
    Ok(())
}

async fn prove_slice_commands(
    repository: &std::path::Path,
    server_origin: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let composed = run_forge(
        repository,
        [
            "change",
            "slice",
            "1",
            "--required",
            "3",
            "--informational",
            "2",
            "--server",
            server_origin,
            "--idempotency-key",
            "60000000-0000-0000-0000-000000000215",
        ],
    )
    .await?;
    assert_success(&composed, "change slice")?;
    assert_eq!(
        String::from_utf8(composed.stdout)?,
        "Composed review slices for alice/project!1\n- Required: !3\n- Informational: !2\n"
    );
    let json = run_forge(
        repository,
        [
            "change",
            "slice",
            "1",
            "--required",
            "3",
            "--informational",
            "2",
            "--json",
            "--server",
            server_origin,
            "--idempotency-key",
            "60000000-0000-0000-0000-000000000215",
        ],
    )
    .await?;
    assert_success(&json, "change slice --json")?;
    let json: serde_json::Value = serde_json::from_slice(&json.stdout)?;
    assert_eq!(json["parent_number"], 1);
    assert_eq!(json["slices"][0]["number"], 2);
    assert_eq!(json["slices"][0]["kind"], "informational");
    assert_eq!(json["slices"][1]["number"], 3);
    assert_eq!(json["slices"][1]["kind"], "required");
    Ok(())
}

async fn prove_merge_commands(
    repository: &std::path::Path,
    server_origin: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let merged = run_forge(
        repository,
        [
            "change",
            "merge",
            "1",
            "--server",
            server_origin,
            "--idempotency-key",
            "60000000-0000-0000-0000-000000000211",
        ],
    )
    .await?;
    assert_success(&merged, "change merge")?;
    assert_eq!(
        String::from_utf8(merged.stdout)?,
        "Merged alice/project!1\n- Revision: 2\n- Commit: 3333333\n- Generation: 6\n"
    );
    let json = run_forge(
        repository,
        [
            "change",
            "merge",
            "1",
            "--json",
            "--revision",
            "2",
            "--server",
            server_origin,
            "--idempotency-key",
            "60000000-0000-0000-0000-000000000211",
        ],
    )
    .await?;
    assert_success(&json, "change merge --json")?;
    let json: serde_json::Value = serde_json::from_slice(&json.stdout)?;
    assert_eq!(json["number"], 1);
    assert_eq!(json["revision_number"], 2);
    assert_eq!(
        json["head_commit_id"],
        "3333333333333333333333333333333333333333"
    );
    assert_eq!(json["generation"], 6);
    Ok(())
}

async fn prove_list_commands(
    repository: &std::path::Path,
    server_origin: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let list = run_forge(repository, ["change", "list", "--server", server_origin]).await?;
    assert_success(&list, "change list")?;
    assert_eq!(
        String::from_utf8(list.stdout)?,
        "- !2 Second \\u{202e}change — feature/\\u{2066}two → main — alice\n\
         - !1 First change — feature/change → main — alice\n"
    );

    let json = run_forge(
        repository,
        ["change", "list", "--json", "--server", server_origin],
    )
    .await?;
    assert_success(&json, "change list --json")?;
    let json: serde_json::Value = serde_json::from_slice(&json.stdout)?;
    assert_eq!(json["changes"][0]["number"], 2);
    assert_eq!(json["changes"][0]["title"], "Second \u{202e}change");
    assert_eq!(
        json["changes"][0]["head_ref_name"],
        "refs/heads/feature/\u{2066}two"
    );
    assert_eq!(json["next_page_token"], "1");
    Ok(())
}

async fn prove_view_commands(
    repository: &std::path::Path,
    server_origin: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let view = run_forge(
        repository,
        ["change", "view", "1", "--server", server_origin],
    )
    .await?;
    assert_success(&view, "change view")?;
    assert_eq!(
        String::from_utf8(view.stdout)?,
        "# Existing \\u{202e}change\n\n- Change: alice/project!1\n- Author: alice\n- Created: 2026-04-24T03:06:40Z\n- Base: ma\\u{202e}in @ 1111111\n- Head: feature/\\u{2066}change @ 3333333\n- Revision: 2\n- State: open\n- Depends on: !2, !1\n- Required slices: !3\n- Informational slices: !4\n- Closes: #1\n\nBody\\u{2066}\\u{1b}[2J\n\n## Reviews\n\n### reviewer · requested changes on revision 2 (current) · 2026-04-24T03:08:22Z\n\nFix\\u{2066}\\u{1b}[2J\n\n### reader · approved revision 1 (stale) · 2026-04-24T03:08:21Z\n"
    );
    let json = run_forge(
        repository,
        ["change", "view", "1", "--json", "--server", server_origin],
    )
    .await?;
    assert_success(&json, "change view --json")?;
    let json: serde_json::Value = serde_json::from_slice(&json.stdout)?;
    assert_eq!(json["number"], 1);
    assert_eq!(json["title"], "Existing \u{202e}change");
    assert_eq!(json["revision"]["number"], 2);
    assert_eq!(json["reviews_current_revision_number"], 2);
    assert_eq!(json["state"], "open");
    assert_eq!(json["dependency_numbers"], serde_json::json!([2, 1]));
    assert_eq!(json["slices"][0]["number"], 3);
    assert_eq!(json["slices"][0]["kind"], "required");
    assert_eq!(json["slices"][1]["kind"], "informational");
    assert_eq!(json["issue_links"][0]["relation"], "closes");
    assert_eq!(json["reviews"][0]["decision"], "request_changes");
    assert_eq!(json["reviews"][0]["body"], "Fix\u{2066}\u{1b}[2J");
    assert_eq!(json["reviews"][1]["decision"], "approve");
    assert_eq!(json["reviews"][1]["is_current"], false);
    Ok(())
}

fn change(request: &CreateChangeRequest) -> Change {
    Change {
        change_id: "80000000-0000-0000-0000-000000000001".to_owned(),
        repository_id: "10000000-0000-0000-0000-000000000211".to_owned(),
        number: 1,
        author: "alice".to_owned(),
        title: request.title.clone(),
        body: request.body.clone(),
        revision: Some(ChangeRevision {
            number: 1,
            base_ref_name: "refs/heads/main".to_owned(),
            base_commit_id: "1111111111111111111111111111111111111111".to_owned(),
            base_generation: 3,
            head_ref_name: request.head_ref_name.clone(),
            head_commit_id: "2222222222222222222222222222222222222222".to_owned(),
            head_generation: 4,
        }),
        issue_links: request.issue_links.clone(),
        created_at_unix_seconds: 1_777_000_000,
        state: ChangeState::Open.into(),
        dependency_numbers: Vec::new(),
        slices: Vec::new(),
        slice_parent: None,
    }
}

fn viewed_change(number: u64) -> Change {
    Change {
        change_id: "80000000-0000-0000-0000-000000000001".to_owned(),
        repository_id: "10000000-0000-0000-0000-000000000211".to_owned(),
        number,
        author: "alice".to_owned(),
        title: "Existing \u{202e}change".to_owned(),
        body: "Body\u{2066}\u{1b}[2J".to_owned(),
        revision: Some(ChangeRevision {
            number: 2,
            base_ref_name: "refs/heads/ma\u{202e}in".to_owned(),
            base_commit_id: "1111111111111111111111111111111111111111".to_owned(),
            base_generation: 3,
            head_ref_name: "refs/heads/feature/\u{2066}change".to_owned(),
            head_commit_id: "3333333333333333333333333333333333333333".to_owned(),
            head_generation: 5,
        }),
        issue_links: vec![forge_protocol::v1::ChangeIssueLink {
            issue_number: 1,
            relation: ChangeIssueRelation::Closes.into(),
        }],
        created_at_unix_seconds: 1_777_000_000,
        state: ChangeState::Open.into(),
        dependency_numbers: vec![2, 1],
        slices: vec![
            ChangeSlice {
                number: 3,
                kind: ChangeSliceKind::Required.into(),
            },
            ChangeSlice {
                number: 4,
                kind: ChangeSliceKind::Informational.into(),
            },
        ],
        slice_parent: None,
    }
}

fn review(
    review_id: &str,
    revision_number: u64,
    reviewer: &str,
    decision: i32,
    body: &str,
    is_current: bool,
) -> ChangeReview {
    ChangeReview {
        review_id: review_id.to_owned(),
        change_id: "80000000-0000-0000-0000-000000000001".to_owned(),
        revision_number,
        reviewer: reviewer.to_owned(),
        decision,
        body: body.to_owned(),
        is_current,
        created_at_unix_seconds: 1_777_000_100 + i64::try_from(revision_number).unwrap_or_default(),
    }
}

fn change_summary(number: u64, title: &str, head_ref_name: &str) -> ChangeSummary {
    ChangeSummary {
        change_id: format!("80000000-0000-0000-0000-{number:012}"),
        repository_id: "10000000-0000-0000-0000-000000000211".to_owned(),
        number,
        author: "alice".to_owned(),
        title: title.to_owned(),
        base_ref_name: "refs/heads/main".to_owned(),
        head_ref_name: head_ref_name.to_owned(),
        created_at_unix_seconds: 1_777_000_000,
    }
}

async fn run_forge<const N: usize>(
    repository: &std::path::Path,
    arguments: [&str; N],
) -> Result<std::process::Output, Box<dyn Error + Send + Sync>> {
    let repository = repository.to_owned();
    let arguments = arguments.map(str::to_owned);
    Ok(tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_forge"))
            .current_dir(repository)
            .env("FORGE_TOKEN", "cli-test-token")
            .args(arguments)
            .output()
    })
    .await??)
}

fn assert_success(
    output: &std::process::Output,
    command: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if !output.status.success() {
        return Err(format!(
            "{command} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    assert!(!String::from_utf8_lossy(&output.stderr).contains("cli-test-token"));
    Ok(())
}

async fn prove_lifecycle_commands(
    repository: &std::path::Path,
    server: &str,
    service: &RecordingChangeService,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let key = "60000000-0000-0000-0000-000000000099";
    for (action, expected) in [
        ("close", ChangeState::Closed),
        ("reopen", ChangeState::Open),
    ] {
        let result = run_forge(
            repository,
            [
                "change",
                action,
                "1",
                "--server",
                server,
                "--idempotency-key",
                key,
            ],
        )
        .await?;
        assert_success(&result, action)?;
        let request = service
            .states
            .lock()
            .await
            .last()
            .cloned()
            .ok_or("no lifecycle request")?;
        assert_eq!(request.owner, "alice");
        assert_eq!(request.repository, "project");
        assert_eq!(request.change_number, 1);
        assert_eq!(request.state, expected as i32);
        assert_eq!(request.idempotency_key, key);
    }
    let rejected = run_forge(
        repository,
        [
            "change",
            "reopen",
            "99",
            "--server",
            server,
            "--idempotency-key",
            key,
        ],
    )
    .await?;
    assert!(!rejected.status.success());
    assert!(
        String::from_utf8(rejected.stderr)?
            .contains(&format!("retry with --idempotency-key {key}"))
    );
    Ok(())
}
