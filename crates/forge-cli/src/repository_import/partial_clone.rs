use std::{collections::BTreeSet, error::Error, io::Read as _, path::Path};

use forge_core::MAX_IMPORT_OBJECTS;

use super::{
    SourceRef,
    git_command::{
        GitOutputLimit, lines as git_lines_bounded, lines_allowing_no_match, lines_with_env,
    },
};

const FETCH_ROOTS_PER_COMMAND: usize = 2_048;
const MAX_SOURCE_REMOTES: usize = 32;
const MAX_REMOTE_CONFIG_BYTES: usize = 8 * 1024;

pub(super) fn hydrate(repository: &Path, refs: &[SourceRef]) -> Result<(), Box<dyn Error>> {
    let promisor = promisor_remote(repository)?;
    let shallow = is_shallow(repository)?;
    if promisor.is_none() && !shallow {
        return Ok(());
    }
    let remote = match promisor.as_deref() {
        Some(remote) => remote.to_owned(),
        None => default_remote(repository)?.ok_or_else(|| {
            std::io::Error::other("shallow source repository has no remote to complete its history")
        })?,
    };
    let roots = refs
        .iter()
        .map(|reference| reference.object_id.to_string())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    if shallow {
        deepen_history(repository, &remote, &shallow_roots(repository)?)?;
    }
    if promisor.is_none() {
        return Ok(());
    }
    let mut previous = Vec::new();
    loop {
        let missing = missing_objects(repository, &roots)?;
        if missing.is_empty() {
            break;
        }
        if missing == previous {
            return Err(std::io::Error::other("partial-clone hydration made no progress").into());
        }
        for objects in missing.chunks(FETCH_ROOTS_PER_COMMAND) {
            run_fetch(
                repository,
                &[
                    "fetch",
                    "--no-write-fetch-head",
                    "--no-tags",
                    "--refetch",
                    "--no-filter",
                    &remote,
                ],
                objects,
                "hydrate partial-clone objects",
            )?;
        }
        previous = missing;
    }
    Ok(())
}

fn missing_objects(repository: &Path, roots: &[String]) -> Result<Vec<String>, Box<dyn Error>> {
    let mut arguments = vec!["rev-list", "--objects", "--missing=print"];
    arguments.extend(roots.iter().map(String::as_str));
    let missing = lines_with_env(
        repository,
        &arguments,
        None,
        GitOutputLimit {
            records: MAX_IMPORT_OBJECTS.saturating_add(1),
            bytes: MAX_IMPORT_OBJECTS.saturating_add(1).saturating_mul(42),
        },
        "inspect promised objects",
        &[("GIT_NO_LAZY_FETCH", "1")],
    )?
    .into_iter()
    .filter_map(|line| line.strip_prefix('?').map(str::to_owned))
    .collect::<BTreeSet<_>>()
    .into_iter()
    .collect::<Vec<_>>();
    if missing.len() > MAX_IMPORT_OBJECTS {
        return Err(std::io::Error::other("source object count exceeds the import limit").into());
    }
    Ok(missing)
}

fn shallow_roots(repository: &Path) -> Result<Vec<String>, Box<dyn Error>> {
    let path = git_lines_bounded(
        repository,
        &["rev-parse", "--git-path", "shallow"],
        None,
        1,
        4 * 1024,
        "locate shallow source boundaries",
    )?
    .into_iter()
    .next()
    .ok_or_else(|| std::io::Error::other("Git returned no shallow boundary path"))?;
    let path = std::path::PathBuf::from(path);
    let path = if path.is_absolute() {
        path
    } else {
        repository.join(path)
    };
    let maximum_bytes = MAX_IMPORT_OBJECTS.saturating_add(1).saturating_mul(41);
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(u64::try_from(maximum_bytes).unwrap_or(u64::MAX))
        .read_to_end(&mut bytes)?;
    if bytes.len() == maximum_bytes {
        return Err(std::io::Error::other(
            "source shallow boundary count exceeds the import limit",
        )
        .into());
    }
    let roots = std::str::from_utf8(&bytes)?
        .lines()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if roots.is_empty()
        || roots.len() > MAX_IMPORT_OBJECTS
        || roots
            .iter()
            .any(|root| root.len() != 40 || !root.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        return Err(std::io::Error::other("Git returned invalid shallow boundaries").into());
    }
    Ok(roots)
}

fn deepen_history(repository: &Path, remote: &str, roots: &[String]) -> Result<(), Box<dyn Error>> {
    for roots in roots.chunks(FETCH_ROOTS_PER_COMMAND) {
        if !is_shallow(repository)? {
            break;
        }
        run_fetch(
            repository,
            &[
                "fetch",
                "--no-write-fetch-head",
                "--no-tags",
                "--deepen=2147483647",
                "--no-filter",
                remote,
            ],
            roots,
            "complete shallow source history",
        )?;
    }
    if is_shallow(repository)? {
        return Err(std::io::Error::other("could not complete shallow source history").into());
    }
    Ok(())
}

fn run_fetch(
    repository: &Path,
    arguments: &[&str],
    roots: &[String],
    action: &str,
) -> Result<(), Box<dyn Error>> {
    let mut arguments = arguments.to_vec();
    arguments.extend(roots.iter().map(String::as_str));
    git_lines_bounded(repository, &arguments, None, 1, 4 * 1024, action)?;
    Ok(())
}

fn is_shallow(repository: &Path) -> Result<bool, Box<dyn Error>> {
    let output = git_lines_bounded(
        repository,
        &["rev-parse", "--is-shallow-repository"],
        None,
        1,
        16,
        "inspect shallow source history",
    )?;
    Ok(output.as_slice() == ["true"])
}

fn default_remote(repository: &Path) -> Result<Option<String>, Box<dyn Error>> {
    let remotes = git_lines_bounded(
        repository,
        &["remote"],
        None,
        MAX_SOURCE_REMOTES,
        MAX_REMOTE_CONFIG_BYTES,
        "list source repository remotes",
    )?;
    Ok(remotes
        .iter()
        .find(|remote| remote.as_str() == "origin")
        .or_else(|| remotes.first())
        .cloned())
}

fn promisor_remote(repository: &Path) -> Result<Option<String>, Box<dyn Error>> {
    let output = lines_allowing_no_match(
        repository,
        &["config", "--get-regexp", "^remote\\..*\\.promisor$"],
        MAX_SOURCE_REMOTES,
        MAX_REMOTE_CONFIG_BYTES,
        "inspect partial-clone configuration",
    )?;
    let remote = output.iter().find_map(|line| {
        let (key, value) = line.split_once(' ')?;
        if value != "true" {
            return None;
        }
        key.strip_prefix("remote.")
            .and_then(|key| key.strip_suffix(".promisor"))
            .map(str::to_owned)
    });
    if remote.as_deref() == Some("") {
        return Err(std::io::Error::other("Git returned an invalid promisor remote").into());
    }
    Ok(remote)
}
