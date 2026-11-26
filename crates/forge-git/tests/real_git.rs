//! Compatibility coverage against the real Git CLI.

use std::{
    error::Error,
    io::{Read, Write},
    net::TcpListener,
    process::{Command, Stdio},
    thread,
    time::Duration,
};

use flate2 as _;
use forge_core::{GitObjectId, GitObjectKind, GitRefName};
use forge_git::{
    AdvertisedRef, PackDecodeError, PackObject, decode_receive_pack, upload_pack_advertisement,
};
use gix_error as _;
use gix_hash as _;
use gix_object as _;
use gix_pack as _;
use gix_packetline as _;
use gix_zlib as _;
use tempfile as _;
use thiserror as _;

#[test]
fn real_git_lists_an_authorized_forge_ref() -> Result<(), Box<dyn Error>> {
    let reference = GitRefName::new("refs/heads/main".to_owned())?;
    let object_id = GitObjectId::from_sha1([0x11; 20]);
    let advertised = AdvertisedRef::new(object_id, &reference);
    let body = upload_pack_advertisement(Some(advertised), &[advertised])?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    let server = thread::spawn(move || -> std::io::Result<()> {
        let (mut stream, _) = listener.accept()?;
        let request = read_http_headers(&mut stream)?;
        let request = String::from_utf8_lossy(&request);
        if !request
            .starts_with("GET /repository.git/info/refs?service=git-upload-pack HTTP/1.1\r\n")
            || !request.contains("Authorization: Bearer test-token\r\n")
        {
            return Err(std::io::Error::other("Git sent an unexpected HTTP request"));
        }
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-upload-pack-advertisement\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )?;
        stream.write_all(&body)
    });

    let output = Command::new("git")
        .args([
            "-c",
            "protocol.version=0",
            "-c",
            "http.extraHeader=Authorization: Bearer test-token",
            "ls-remote",
            &format!("http://{address}/repository.git"),
        ])
        .output()?;
    server
        .join()
        .map_err(|_| std::io::Error::other("test HTTP server panicked"))??;

    assert!(
        output.status.success(),
        "git ls-remote failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout)?,
        format!("{object_id}\tHEAD\n{object_id}\trefs/heads/main\n")
    );
    Ok(())
}

#[test]
fn real_git_thin_pack_resolves_an_existing_base() -> Result<(), Box<dyn Error>> {
    let repository = tempfile::tempdir()?;
    run_git(repository.path(), &["init", "--quiet"])?;
    run_git(repository.path(), &["config", "user.name", "Forge Test"])?;
    run_git(
        repository.path(),
        &["config", "user.email", "forge@example.invalid"],
    )?;
    let base_body = vec![b'a'; 64 * 1024];
    let mut next_body = base_body.clone();
    next_body[32 * 1024..32 * 1024 + 16].fill(b'b');
    std::fs::write(repository.path().join("payload"), &base_body)?;
    run_git(repository.path(), &["add", "payload"])?;
    run_git(repository.path(), &["commit", "--quiet", "-m", "base"])?;
    let base_commit = rev_parse(repository.path(), "HEAD")?;
    let base_id = rev_parse(repository.path(), "HEAD:payload")?;
    std::fs::write(repository.path().join("payload"), &next_body)?;
    run_git(repository.path(), &["commit", "--quiet", "-am", "next"])?;
    let next_commit = rev_parse(repository.path(), "HEAD")?;
    let next_id = rev_parse(repository.path(), "HEAD:payload")?;
    let pack = pack_thin_delta(repository.path(), base_commit, next_commit)?;

    let missing = decode_receive_pack(&pack, &[]);
    assert!(
        matches!(missing, Err(PackDecodeError::MissingBases(ref ids)) if ids == &[base_id]),
        "thin pack did not request its external base: {missing:?}"
    );

    let objects = decode_receive_pack(
        &pack,
        &[PackObject::new(base_id, GitObjectKind::Blob, &base_body)],
    )?;

    assert_eq!(objects.len(), 3);
    let blob = objects
        .iter()
        .find(|object| object.id() == next_id)
        .ok_or_else(|| std::io::Error::other("thin pack omitted its updated blob"))?;
    assert_eq!(blob.kind(), GitObjectKind::Blob);
    assert_eq!(blob.body(), next_body);
    Ok(())
}

fn run_git(repository: &std::path::Path, arguments: &[&str]) -> Result<(), Box<dyn Error>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(arguments)
        .output()?;
    if !output.status.success() {
        return Err(std::io::Error::other(format!(
            "git {} failed: {}",
            arguments.join(" "),
            String::from_utf8_lossy(&output.stderr)
        ))
        .into());
    }
    Ok(())
}

fn rev_parse(repository: &std::path::Path, revision: &str) -> Result<GitObjectId, Box<dyn Error>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(["rev-parse", revision])
        .output()?;
    if !output.status.success() {
        return Err(std::io::Error::other(format!(
            "git rev-parse failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ))
        .into());
    }
    parse_sha1(String::from_utf8(output.stdout)?.trim())
}

fn pack_thin_delta(
    repository: &std::path::Path,
    base_commit: GitObjectId,
    next_commit: GitObjectId,
) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repository)
        .args([
            "pack-objects",
            "--stdout",
            "--thin",
            "--revs",
            "--delta-base-offset",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    write!(
        child
            .stdin
            .take()
            .ok_or_else(|| std::io::Error::other("git pack-objects stdin was absent"))?,
        "{next_commit}\n^{base_commit}\n"
    )?;
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(std::io::Error::other(format!(
            "git pack-objects failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ))
        .into());
    }
    Ok(output.stdout)
}

fn parse_sha1(hex: &str) -> Result<GitObjectId, Box<dyn Error>> {
    if hex.len() != 40 {
        return Err(std::io::Error::other("Git returned a non-SHA-1 object ID").into());
    }
    let mut bytes = [0_u8; 20];
    for (byte, pair) in bytes.iter_mut().zip(hex.as_bytes().chunks_exact(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair)?, 16)?;
    }
    Ok(GitObjectId::from_sha1(bytes))
}

fn read_http_headers(stream: &mut std::net::TcpStream) -> std::io::Result<Vec<u8>> {
    const MAX_HEADER_BYTES: usize = 16 * 1024;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut request = Vec::with_capacity(1024);
    let mut chunk = [0_u8; 1024];
    while request.len() < MAX_HEADER_BYTES {
        let remaining = MAX_HEADER_BYTES - request.len();
        let read_length = remaining.min(chunk.len());
        let received = stream.read(&mut chunk[..read_length])?;
        if received == 0 {
            break;
        }
        request.extend_from_slice(&chunk[..received]);
        if request.windows(4).any(|part| part == b"\r\n\r\n") {
            return Ok(request);
        }
    }
    Err(std::io::Error::other(
        "Git HTTP headers were incomplete or exceeded the fixed bound",
    ))
}
