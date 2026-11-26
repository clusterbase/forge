//! Shared process helpers for change command tests.

use std::{error::Error, path::Path, process::Command};

use tonic::{Request, Status};

pub(super) fn require_auth<T>(request: &Request<T>) -> Result<(), Status> {
    match request
        .metadata()
        .get("authorization")
        .and_then(|value| value.to_str().ok())
    {
        Some("Bearer cli-test-token") => Ok(()),
        _ => Err(Status::unauthenticated("missing authorization")),
    }
}

pub(super) fn git(arguments: &[&str]) -> Result<(), Box<dyn Error + Send + Sync>> {
    let output = Command::new("git").args(arguments).output()?;
    if !output.status.success() {
        return Err(format!("git failed: {}", String::from_utf8_lossy(&output.stderr)).into());
    }
    Ok(())
}

pub(super) fn path(path: &Path) -> Result<&str, Box<dyn Error + Send + Sync>> {
    path.to_str().ok_or_else(|| "test path is not UTF-8".into())
}
