//! The Forge command-line client.

use std::{error::Error, io, io::Write as _, process::ExitCode};

#[cfg(test)]
use axum as _;
use base64 as _;
use chrono as _;
use clap as _;
use forge_core as _;
use forge_objects as _;
use forge_protocol as _;
use getrandom as _;
use home as _;
#[cfg(test)]
use http_body_util as _;
#[cfg(test)]
use hyper as _;
#[cfg(test)]
use hyper_util as _;
use rustls as _;
use serde as _;
use serde_json as _;
use sha2 as _;
use tempfile as _;
use thiserror as _;
use toml_edit as _;
use tonic as _;
use ureq as _;
use url as _;
use uuid as _;
use webbrowser as _;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _write_result = writeln!(io::stderr().lock(), "error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(forge_cli::run(
            std::env::args_os(),
            &mut io::stdout().lock(),
        ))
}
