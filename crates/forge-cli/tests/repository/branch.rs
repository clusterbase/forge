use std::{error::Error, process::Command};

use super::{IDEMPOTENCY_KEY, RecordedBranchRequests, RecordedProtectionRequests, git, path};

pub(super) async fn list(
    recorded: &RecordedBranchRequests,
    address: std::net::SocketAddr,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let repository = tempfile::tempdir()?;
    git(&["init", "--initial-branch=main", path(repository.path())?])?;
    git(&[
        "-C",
        path(repository.path())?,
        "remote",
        "add",
        "origin",
        &format!("http://{address}/alice/project.git"),
    ])?;
    let markdown = Command::new(env!("CARGO_BIN_EXE_forge"))
        .current_dir(repository.path())
        .env("FORGE_TOKEN", "cli-test-token")
        .args(["branch", "list", "--server", &format!("http://{address}")])
        .output()?;
    assert!(
        markdown.status.success(),
        "forge branch list failed: {}",
        String::from_utf8_lossy(&markdown.stderr)
    );
    assert_eq!(
        String::from_utf8(markdown.stdout)?,
        "- alpha (protected: 2 approvals) — `aaaaaaa`\n- main (default) — `bbbbbbb`\n"
    );
    let json = Command::new(env!("CARGO_BIN_EXE_forge"))
        .current_dir(repository.path())
        .env("FORGE_TOKEN", "cli-test-token")
        .args([
            "branch",
            "list",
            "--server",
            &format!("http://{address}"),
            "--json",
            "--limit",
            "2",
        ])
        .output()?;
    assert!(
        json.status.success(),
        "forge branch list --json failed: {}",
        String::from_utf8_lossy(&json.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&json.stdout)?;
    assert_eq!(json["branches"][1]["ref_name"], "refs/heads/main");
    assert_eq!(json["branches"][0]["required_approvals"], 2);
    assert_eq!(json["next_page_token"], "next-page");
    let requests = recorded.lock().await;
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|(authorization, request)| {
        authorization == "Bearer cli-test-token"
            && request.owner == "alice"
            && request.name == "project"
            && request.page_token.is_empty()
    }));
    assert_eq!(requests[0].1.page_size, 30);
    assert_eq!(requests[1].1.page_size, 2);
    drop(requests);
    Ok(())
}

pub(super) async fn protection(
    recorded: &RecordedProtectionRequests,
    address: std::net::SocketAddr,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    for (action, approvals, expected) in [
        (
            "protect",
            Some("2"),
            "Protected main (2 approvals required)\n",
        ),
        ("unprotect", None, "Unprotected main\n"),
    ] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_forge"));
        command.env("FORGE_TOKEN", "cli-test-token").args([
            "branch",
            action,
            "main",
            "--repo",
            "alice/project",
            "--server",
            &format!("http://{address}"),
            "--idempotency-key",
            IDEMPOTENCY_KEY,
        ]);
        if let Some(value) = approvals {
            command.args(["--required-approvals", value]);
        }
        let output = command.output()?;
        assert!(
            output.status.success(),
            "forge branch {action} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8(output.stdout)?, expected);
    }
    let requests = recorded.lock().await;
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|(authorization, request)| authorization
        == "Bearer cli-test-token"
        && request.owner == "alice"
        && request.name == "project"
        && request.ref_name == "refs/heads/main"
        && request.idempotency_key == IDEMPOTENCY_KEY));
    assert_eq!(requests[0].1.required_approvals, Some(2));
    assert_eq!(requests[1].1.required_approvals, None);
    drop(requests);
    Ok(())
}
