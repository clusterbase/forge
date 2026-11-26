//! Close and reopen are first-class CLI commands.
use axum as _;
use base64 as _;
use chrono as _;
use clap as _;
use forge_cli as _;
use forge_core as _;
use forge_objects as _;
use forge_protocol as _;
use getrandom as _;
use home as _;
use http_body_util as _;
use hyper as _;
use hyper_util as _;
use rustls as _;
use serde as _;
use serde_json as _;
use sha2 as _;
use std::{error::Error, process::Command};
use tempfile as _;
use thiserror as _;
use tokio as _;
use toml_edit as _;
use tonic as _;
use ureq as _;
use url as _;
use uuid as _;
use webbrowser as _;

#[test]
fn lifecycle_commands_accept_numbers_and_retry_keys() -> Result<(), Box<dyn Error>> {
    for action in ["close", "reopen"] {
        let output = Command::new(env!("CARGO_BIN_EXE_forge"))
            .args(["change", action, "--help"])
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8(output.stdout)?;
        assert!(text.contains("NUMBER"));
        assert!(text.contains("--idempotency-key"));
    }
    Ok(())
}
