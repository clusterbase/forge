use std::{
    error::Error,
    io::{BufRead, BufReader, Read, Write},
    path::Path,
    process::{Command, Stdio},
};

#[derive(Clone, Copy)]
pub(super) struct GitOutputLimit {
    pub(super) records: usize,
    pub(super) bytes: usize,
}

#[derive(Clone, Copy)]
struct GitInvocation<'a> {
    limit: GitOutputLimit,
    action: &'a str,
    environment: &'a [(&'a str, &'a str)],
    allow_no_match: bool,
}

pub(super) fn lines(
    repository: &Path,
    arguments: &[&str],
    input: Option<&[u8]>,
    maximum_records: usize,
    maximum_bytes: usize,
    action: &str,
) -> Result<Vec<String>, Box<dyn Error>> {
    lines_with_env(
        repository,
        arguments,
        input,
        GitOutputLimit {
            records: maximum_records,
            bytes: maximum_bytes,
        },
        action,
        &[],
    )
}

pub(super) fn lines_with_env(
    repository: &Path,
    arguments: &[&str],
    input: Option<&[u8]>,
    limit: GitOutputLimit,
    action: &str,
    environment: &[(&str, &str)],
) -> Result<Vec<String>, Box<dyn Error>> {
    lines_with_env_inner(
        repository,
        arguments,
        input,
        GitInvocation {
            limit,
            action,
            environment,
            allow_no_match: false,
        },
    )
}

pub(super) fn lines_allowing_no_match(
    repository: &Path,
    arguments: &[&str],
    maximum_records: usize,
    maximum_bytes: usize,
    action: &str,
) -> Result<Vec<String>, Box<dyn Error>> {
    lines_with_env_inner(
        repository,
        arguments,
        None,
        GitInvocation {
            limit: GitOutputLimit {
                records: maximum_records,
                bytes: maximum_bytes,
            },
            action,
            environment: &[],
            allow_no_match: true,
        },
    )
}

fn lines_with_env_inner(
    repository: &Path,
    arguments: &[&str],
    input: Option<&[u8]>,
    invocation: GitInvocation<'_>,
) -> Result<Vec<String>, Box<dyn Error>> {
    let GitInvocation {
        limit,
        action,
        environment,
        allow_no_match,
    } = invocation;
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repository)
        .envs(environment.iter().copied())
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| std::io::Error::other("could not open Git stdin"))?;
    let input = input.unwrap_or_default().to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| std::io::Error::other("could not open Git stderr"))?;
    let stderr_reader = std::thread::spawn(move || read_bounded_stderr(stderr));
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("could not open Git stdout"))?;
    let mut reader = BufReader::new(stdout);
    let mut records = Vec::new();
    let mut total_bytes = 0_usize;
    loop {
        let mut record = Vec::new();
        let read = reader.read_until(b'\n', &mut record)?;
        if read == 0 {
            break;
        }
        total_bytes = total_bytes.saturating_add(read);
        if records.len() >= limit.records || total_bytes > limit.bytes {
            let _ = child.kill();
            let _ = child.wait();
            let _ = writer.join();
            let _ = stderr_reader.join();
            return Err(std::io::Error::other(format!(
                "could not {action}: Git output exceeded the import limit"
            ))
            .into());
        }
        if record.last() == Some(&b'\n') {
            record.pop();
        }
        if record.last() == Some(&b'\r') {
            record.pop();
        }
        records.push(String::from_utf8(record)?);
    }
    let status = child.wait()?;
    let write_result = writer
        .join()
        .map_err(|_| std::io::Error::other("Git input writer panicked"))?;
    let stderr = stderr_reader
        .join()
        .map_err(|_| std::io::Error::other("Git stderr reader panicked"))??;
    if !(status.success() || allow_no_match && status.code() == Some(1)) {
        return Err(std::io::Error::other(format!(
            "could not {action}: {}",
            String::from_utf8_lossy(&stderr).trim()
        ))
        .into());
    }
    write_result?;
    Ok(records)
}

fn read_bounded_stderr(mut stderr: impl Read) -> std::io::Result<Vec<u8>> {
    const MAX_RETAINED_STDERR_BYTES: usize = 64 * 1024;
    let mut retained = Vec::new();
    let mut buffer = [0_u8; 8 * 1024];
    loop {
        let read = stderr.read(&mut buffer)?;
        if read == 0 {
            return Ok(retained);
        }
        let remaining = MAX_RETAINED_STDERR_BYTES.saturating_sub(retained.len());
        retained.extend_from_slice(&buffer[..read.min(remaining)]);
    }
}
