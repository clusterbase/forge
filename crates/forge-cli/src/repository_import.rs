use std::{
    collections::HashMap,
    error::Error,
    io::Write,
    path::{Path, PathBuf},
    process::{Command as ProcessCommand, Stdio},
    time::Duration,
};

use clap::{Arg, Command};
use forge_core::{
    GitObjectId, GitObjectKind, GitRefName, MAX_GIT_OBJECT_BYTES, MAX_IMPORT_BYTES,
    MAX_IMPORT_OBJECTS, MAX_IMPORT_REF_PAGES, MAX_IMPORT_REFS_PER_PAGE, MAX_IMPORT_SEGMENTS,
    MAX_SEGMENT_BYTES, MAX_SEGMENT_OBJECTS, RepositoryName,
};
use forge_objects::{GitObject, SEGMENT_HEADER_LENGTH, encode_segment};
use forge_protocol::v1::{
    BeginRepositoryImportRequest, FinalizeRepositoryImportRequest, RepositoryImportRef,
    RepositoryImportState, RepositoryImportStatus, StageRepositoryImportRefsRequest,
    repository_import_service_client::RepositoryImportServiceClient,
};
use sha2::{Digest, Sha256};
use tonic::{Request, metadata::MetadataValue};
use uuid::Uuid;

use crate::{
    auth, control_endpoint_for_origin, create_repository, required_argument, server_origin,
    server_override_argument, server_url::ForgeServerOrigin, tls,
};

use self::{
    git_command::lines as git_lines_bounded,
    identity::{
        import_attempt_uuid, ref_page_checksum, repository_creation_uuid, snapshot_checksum,
    },
};

const IMPORT_CONTROL_TIMEOUT: Duration = Duration::from_mins(10);
const IMPORT_HTTP_TIMEOUT: Duration = Duration::from_mins(3);
const MAX_FAILED_IMPORT_RESTARTS: u32 = 32;
const SEGMENT_TRAILER_BYTES: u64 = 32;
const SEGMENT_INDEX_ENTRY_BYTES: u64 = 40;

pub(super) fn command() -> Command {
    Command::new("import")
        .about("Import every branch, tag, and reachable object from a local Git repository")
        .arg(
            Arg::new("name")
                .required(true)
                .value_name("NAME")
                .help("New repository name within your Forge namespace"),
        )
        .arg(server_override_argument())
        .arg(
            Arg::new("source")
                .long("source")
                .required(true)
                .value_name("PATH")
                .value_parser(clap::value_parser!(PathBuf))
                .help(
                    "Local normal or bare repository; shallow and partial sources hydrate in place",
                ),
        )
}

pub(super) async fn run(
    matches: &clap::ArgMatches,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let server = server_origin(matches)?;
    let name = RepositoryName::new(
        required_argument(matches, "name", "repo import requires a repository name")?.to_owned(),
    )?;
    let source = matches
        .get_one::<PathBuf>("source")
        .ok_or_else(|| std::io::Error::other("repo import requires --source"))?;
    writeln!(output, "inventory: {}", source.display())?;
    let inventory = SourceRepository::open(source)?.inventory()?;
    writeln!(
        output,
        "objects: {} in {} segments",
        inventory.objects.len(),
        inventory.segments.len()
    )?;
    writeln!(output, "refs: {}", inventory.refs.len())?;
    let token = auth::access_token()?;
    let default_branch = inventory.default_branch()?;
    let creation_key = repository_creation_uuid(&server, &name, default_branch);
    let created =
        create_repository(&server, &token, &name, default_branch, creation_key, output).await?;
    let mut control = ImportControl::connect(&server, &token).await?;
    let (attempt_id, status) = begin_resumable_import(
        &mut control,
        &server,
        created.id,
        created.owner.as_str(),
        &name,
        inventory.snapshot_checksum,
    )
    .await?;
    let target = ImportTarget {
        server: &server,
        token: &token,
        owner: created.owner.as_str(),
        name: name.as_str(),
        attempt_id,
    };
    transfer_segments(&target, &inventory, &status, output).await?;
    transfer_refs(&mut control, &target, &inventory, &status, output).await?;
    let generation = control
        .finalize(
            created.owner.as_str(),
            name.as_str(),
            attempt_id,
            inventory.segments.len(),
            inventory.ref_pages().count(),
        )
        .await?;
    writeln!(output, "imported: generation {generation}")?;
    writeln!(output, "remote: {}", created.remote)?;
    Ok(())
}

async fn begin_resumable_import(
    control: &mut ImportControl,
    server: &ForgeServerOrigin,
    repository_id: Uuid,
    owner: &str,
    name: &RepositoryName,
    snapshot: [u8; 32],
) -> Result<(Uuid, RepositoryImportStatus), Box<dyn Error>> {
    for restart in 0..=MAX_FAILED_IMPORT_RESTARTS {
        let attempt_id = import_attempt_uuid(server, repository_id, &snapshot, restart);
        let status = control
            .begin(owner, name.as_str(), attempt_id, snapshot)
            .await?;
        match status.state() {
            RepositoryImportState::Failed => {}
            RepositoryImportState::Unspecified => {
                return Err(std::io::Error::other("Forge returned an invalid import state").into());
            }
            RepositoryImportState::Active
            | RepositoryImportState::Sealed
            | RepositoryImportState::Published => return Ok((attempt_id, status)),
        }
    }
    Err(std::io::Error::other("source snapshot exceeded the failed import retry limit").into())
}

struct SourceRepository {
    path: PathBuf,
}

struct SourceInventory {
    source: SourceRepository,
    default_ref: GitRefName,
    refs: Vec<SourceRef>,
    objects: Vec<ObjectSpec>,
    segments: Vec<std::ops::Range<usize>>,
    snapshot_checksum: [u8; 32],
}

#[derive(Clone)]
struct SourceRef {
    name: GitRefName,
    object_id: GitObjectId,
}

struct ObjectSpec {
    id: GitObjectId,
    kind: GitObjectKind,
    size: u64,
}

impl SourceRepository {
    fn open(path: &Path) -> Result<Self, Box<dyn Error>> {
        let path = path.canonicalize()?;
        git(
            &path,
            &["rev-parse", "--git-dir"],
            None,
            "open source repository",
        )?;
        Ok(Self { path })
    }

    fn inventory(self) -> Result<SourceInventory, Box<dyn Error>> {
        let default_ref = git(
            &self.path,
            &["symbolic-ref", "HEAD"],
            None,
            "read default branch",
        )?;
        let default_ref = GitRefName::new(default_ref.trim().to_owned())?;
        if !default_ref.as_str().starts_with("refs/heads/") {
            return Err(std::io::Error::other("source HEAD is not a local branch").into());
        }
        let refs = self.refs()?;
        if !refs.iter().any(|reference| reference.name == default_ref) {
            return Err(std::io::Error::other("source default branch has no ref target").into());
        }
        partial_clone::hydrate(&self.path, &refs)?;
        let object_ids = self.reachable_object_ids(&refs)?;
        let objects = self.object_specs(&object_ids)?;
        enforce_inventory_limits(&objects, refs.len())?;
        let segments = partition_segments(&objects)?;
        let snapshot_checksum = snapshot_checksum(&default_ref, &refs, &objects);
        Ok(SourceInventory {
            source: self,
            default_ref,
            refs,
            objects,
            segments,
            snapshot_checksum,
        })
    }

    fn refs(&self) -> Result<Vec<SourceRef>, Box<dyn Error>> {
        let maximum_refs = MAX_IMPORT_REF_PAGES * MAX_IMPORT_REFS_PER_PAGE;
        let count = format!("--count={}", maximum_refs.saturating_add(1));
        let output = git_lines_bounded(
            &self.path,
            &[
                "for-each-ref",
                &count,
                "--format=%(refname) %(objectname)",
                "refs/heads",
                "refs/tags",
            ],
            None,
            maximum_refs.saturating_add(1),
            maximum_refs.saturating_add(1).saturating_mul(1_100),
            "inventory branches and tags",
        )?;
        let mut refs = output
            .into_iter()
            .map(|line| {
                let (name, object_id) = line
                    .split_once(' ')
                    .ok_or_else(|| std::io::Error::other("Git returned an invalid ref record"))?;
                Ok(SourceRef {
                    name: GitRefName::new(name.to_owned())?,
                    object_id: object_id.parse()?,
                })
            })
            .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
        if refs.len() > maximum_refs {
            return Err(std::io::Error::other("source ref count exceeds the import limit").into());
        }
        refs.sort_unstable_by(|left, right| left.name.as_str().cmp(right.name.as_str()));
        Ok(refs)
    }

    fn reachable_object_ids(&self, refs: &[SourceRef]) -> Result<Vec<GitObjectId>, Box<dyn Error>> {
        let roots = refs
            .iter()
            .map(|reference| reference.object_id.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let output = git_lines_bounded(
            &self.path,
            &["rev-list", "--objects", "--no-object-names", "--stdin"],
            Some(format!("{roots}\n").as_bytes()),
            MAX_IMPORT_OBJECTS.saturating_add(1),
            MAX_IMPORT_OBJECTS.saturating_add(1).saturating_mul(42),
            "inventory reachable objects",
        )?;
        let mut ids = output
            .iter()
            .map(|line| line.parse::<GitObjectId>())
            .collect::<Result<Vec<_>, _>>()?;
        if ids.len() > MAX_IMPORT_OBJECTS {
            return Err(
                std::io::Error::other("source object count exceeds the import limit").into(),
            );
        }
        ids.sort_unstable();
        ids.dedup();
        Ok(ids)
    }

    fn object_specs(&self, ids: &[GitObjectId]) -> Result<Vec<ObjectSpec>, Box<dyn Error>> {
        let input = object_id_input(ids);
        let output = git_lines_bounded(
            &self.path,
            &[
                "cat-file",
                "--batch-check=%(objectname) %(objecttype) %(objectsize)",
            ],
            Some(&input),
            ids.len(),
            ids.len().saturating_mul(128),
            "inspect reachable objects",
        )?;
        let specs = output
            .into_iter()
            .map(|line| {
                let fields = line.split_whitespace().collect::<Vec<_>>();
                if fields.len() != 3 {
                    return Err(
                        std::io::Error::other("Git returned invalid object metadata").into(),
                    );
                }
                Ok(ObjectSpec {
                    id: fields[0].parse()?,
                    kind: parse_kind(fields[1])?,
                    size: fields[2].parse()?,
                })
            })
            .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
        if specs.len() != ids.len() || specs.iter().zip(ids).any(|(spec, id)| spec.id != *id) {
            return Err(std::io::Error::other("Git object inventory changed while reading").into());
        }
        Ok(specs)
    }

    fn segment(&self, specs: &[ObjectSpec]) -> Result<Vec<u8>, Box<dyn Error>> {
        let ids = specs.iter().map(|spec| spec.id).collect::<Vec<_>>();
        let raw = git_bytes(
            &self.path,
            &["cat-file", "--batch"],
            &object_id_input(&ids),
            "read reachable objects",
        )?;
        let objects = parse_batch_objects(&raw, specs)?;
        Ok(encode_segment(&objects)?.into_bytes())
    }
}

impl SourceInventory {
    fn default_branch(&self) -> Result<&str, std::io::Error> {
        self.default_ref
            .as_str()
            .strip_prefix("refs/heads/")
            .ok_or_else(|| std::io::Error::other("source default ref is not a branch"))
    }

    fn ref_pages(&self) -> impl ExactSizeIterator<Item = &[SourceRef]> {
        self.refs.chunks(MAX_IMPORT_REFS_PER_PAGE)
    }
}

struct ImportTarget<'a> {
    server: &'a ForgeServerOrigin,
    token: &'a str,
    owner: &'a str,
    name: &'a str,
    attempt_id: Uuid,
}

async fn transfer_segments(
    target: &ImportTarget<'_>,
    inventory: &SourceInventory,
    status: &RepositoryImportStatus,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let accepted = status
        .segments
        .iter()
        .map(|receipt| (receipt.position, receipt.checksum.as_slice()))
        .collect::<HashMap<_, _>>();
    for (position, range) in inventory.segments.iter().enumerate() {
        let bytes = inventory
            .source
            .segment(&inventory.objects[range.clone()])?;
        let checksum: [u8; 32] = Sha256::digest(&bytes).into();
        let position_u32 = u32::try_from(position)?;
        if accepted
            .get(&position_u32)
            .is_some_and(|saved| **saved == checksum)
        {
            writeln!(
                output,
                "segment {}/{}: already uploaded",
                position + 1,
                inventory.segments.len()
            )?;
            continue;
        }
        upload_segment(target, u16::try_from(position)?, bytes).await?;
        writeln!(
            output,
            "segment {}/{}: uploaded",
            position + 1,
            inventory.segments.len()
        )?;
    }
    Ok(())
}

async fn upload_segment(
    target: &ImportTarget<'_>,
    position: u16,
    bytes: Vec<u8>,
) -> Result<(), Box<dyn Error>> {
    let mut url = target.server.as_url().clone();
    url.path_segments_mut()
        .map_err(|()| std::io::Error::other("Forge server cannot contain import paths"))?
        .pop_if_empty()
        .push("imports")
        .push(target.owner)
        .push(target.name)
        .push(&target.attempt_id.to_string())
        .push("segments")
        .push(&position.to_string());
    let token = target.token.to_owned();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let response = tls::http_agent(IMPORT_HTTP_TIMEOUT)
            .map_err(|error| error.to_string())?
            .post(url.as_str())
            .header("authorization", &format!("Bearer {token}"))
            .header("content-type", "application/x-forge-segment")
            .send(bytes)
            .map_err(|error| error.to_string())?;
        if response.status().as_u16() == 204 {
            Ok(())
        } else {
            Err(format!(
                "segment upload returned HTTP {}",
                response.status()
            ))
        }
    })
    .await
    .map_err(|error| std::io::Error::other(format!("segment upload task failed: {error}")))?
    .map_err(|error| std::io::Error::other(error).into())
}

async fn transfer_refs(
    control: &mut ImportControl,
    target: &ImportTarget<'_>,
    inventory: &SourceInventory,
    status: &RepositoryImportStatus,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let accepted = status
        .ref_pages
        .iter()
        .map(|receipt| (receipt.position, receipt.checksum.as_slice()))
        .collect::<HashMap<_, _>>();
    let page_count = inventory.ref_pages().count();
    for (position, refs) in inventory.ref_pages().enumerate() {
        let checksum = ref_page_checksum(refs);
        let position_u32 = u32::try_from(position)?;
        if accepted
            .get(&position_u32)
            .is_some_and(|saved| **saved == checksum)
        {
            writeln!(
                output,
                "refs {}/{}: already uploaded",
                position + 1,
                page_count
            )?;
            continue;
        }
        control
            .stage_refs(target, position_u32, checksum, refs)
            .await?;
        writeln!(output, "refs {}/{}: uploaded", position + 1, page_count)?;
    }
    Ok(())
}

struct ImportControl {
    token: MetadataValue<tonic::metadata::Ascii>,
    client: RepositoryImportServiceClient<tonic::transport::Channel>,
}

impl ImportControl {
    async fn connect(server: &ForgeServerOrigin, token: &str) -> Result<Self, Box<dyn Error>> {
        let endpoint = control_endpoint_for_origin(server, token, IMPORT_CONTROL_TIMEOUT)?;
        Ok(Self {
            token: MetadataValue::try_from(format!("Bearer {token}"))?,
            client: RepositoryImportServiceClient::connect(endpoint).await?,
        })
    }

    async fn begin(
        &mut self,
        owner: &str,
        name: &str,
        attempt_id: Uuid,
        snapshot_checksum: [u8; 32],
    ) -> Result<RepositoryImportStatus, Box<dyn Error>> {
        self.client
            .begin_repository_import(self.request(BeginRepositoryImportRequest {
                owner: owner.to_owned(),
                name: name.to_owned(),
                attempt_id: attempt_id.to_string(),
                snapshot_checksum: snapshot_checksum.to_vec(),
            }))
            .await
            .map(tonic::Response::into_inner)
            .map_err(|error| std::io::Error::other(format!("import start failed: {error}")).into())
    }

    async fn stage_refs(
        &mut self,
        target: &ImportTarget<'_>,
        position: u32,
        checksum: [u8; 32],
        refs: &[SourceRef],
    ) -> Result<(), Box<dyn Error>> {
        let request = self.request(StageRepositoryImportRefsRequest {
            owner: target.owner.to_owned(),
            name: target.name.to_owned(),
            attempt_id: target.attempt_id.to_string(),
            position,
            checksum: checksum.to_vec(),
            refs: refs
                .iter()
                .map(|reference| RepositoryImportRef {
                    ref_name: reference.name.as_str().to_owned(),
                    object_id: reference.object_id.to_string(),
                })
                .collect(),
        });
        self.client
            .stage_repository_import_refs(request)
            .await
            .map(|_| ())
            .map_err(|error| std::io::Error::other(format!("ref upload failed: {error}")).into())
    }

    async fn finalize(
        &mut self,
        owner: &str,
        name: &str,
        attempt_id: Uuid,
        segment_count: usize,
        ref_page_count: usize,
    ) -> Result<i64, Box<dyn Error>> {
        let request = self.request(FinalizeRepositoryImportRequest {
            owner: owner.to_owned(),
            name: name.to_owned(),
            attempt_id: attempt_id.to_string(),
            segment_count: u32::try_from(segment_count)?,
            ref_page_count: u32::try_from(ref_page_count)?,
        });
        self.client
            .finalize_repository_import(request)
            .await
            .map(|response| response.into_inner().generation)
            .map_err(|error| {
                std::io::Error::other(format!("import finalization failed: {error}")).into()
            })
    }

    fn request<T>(&self, message: T) -> Request<T> {
        let mut request = Request::new(message);
        request.set_timeout(IMPORT_CONTROL_TIMEOUT);
        request
            .metadata_mut()
            .insert("authorization", self.token.clone());
        request
    }
}

fn partition_segments(
    objects: &[ObjectSpec],
) -> Result<Vec<std::ops::Range<usize>>, Box<dyn Error>> {
    let mut segments = Vec::new();
    let mut start = 0;
    let mut bytes = u64::try_from(SEGMENT_HEADER_LENGTH)? + SEGMENT_TRAILER_BYTES;
    for (index, object) in objects.iter().enumerate() {
        let addition = object.size + SEGMENT_INDEX_ENTRY_BYTES;
        let full = index - start == MAX_SEGMENT_OBJECTS || bytes + addition > MAX_SEGMENT_BYTES;
        if full {
            segments.push(start..index);
            start = index;
            bytes = u64::try_from(SEGMENT_HEADER_LENGTH)? + SEGMENT_TRAILER_BYTES;
        }
        bytes += addition;
    }
    if start < objects.len() {
        segments.push(start..objects.len());
    }
    if segments.len() > MAX_IMPORT_SEGMENTS {
        return Err(std::io::Error::other("source needs more than 128 import segments").into());
    }
    Ok(segments)
}

fn enforce_inventory_limits(objects: &[ObjectSpec], refs: usize) -> Result<(), Box<dyn Error>> {
    if objects.is_empty() || objects.len() > MAX_IMPORT_OBJECTS {
        return Err(std::io::Error::other("source object count exceeds the import limit").into());
    }
    if refs == 0 || refs > MAX_IMPORT_REF_PAGES * MAX_IMPORT_REFS_PER_PAGE {
        return Err(std::io::Error::other("source ref count exceeds the import limit").into());
    }
    let bytes = objects.iter().try_fold(0_u64, |total, object| {
        total
            .checked_add(object.size)
            .ok_or_else(|| std::io::Error::other("source size overflow"))
    })?;
    if bytes > MAX_IMPORT_BYTES
        || objects
            .iter()
            .any(|object| object.size > MAX_GIT_OBJECT_BYTES)
    {
        return Err(std::io::Error::other("source object bytes exceed the import limit").into());
    }
    Ok(())
}

fn parse_batch_objects(raw: &[u8], specs: &[ObjectSpec]) -> Result<Vec<GitObject>, Box<dyn Error>> {
    let mut cursor = 0;
    let mut objects = Vec::with_capacity(specs.len());
    for spec in specs {
        let header_end = raw[cursor..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|offset| cursor + offset)
            .ok_or_else(|| std::io::Error::other("Git truncated an object header"))?;
        let header = std::str::from_utf8(&raw[cursor..header_end])?;
        let expected = format!("{} {} {}", spec.id, kind_name(spec.kind), spec.size);
        if header != expected {
            return Err(std::io::Error::other("Git object changed while reading").into());
        }
        let body_start = header_end + 1;
        let body_end = body_start
            .checked_add(usize::try_from(spec.size)?)
            .ok_or_else(|| std::io::Error::other("Git object length overflow"))?;
        let body = raw
            .get(body_start..body_end)
            .ok_or_else(|| std::io::Error::other("Git truncated an object body"))?;
        if raw.get(body_end) != Some(&b'\n') {
            return Err(std::io::Error::other("Git omitted an object terminator").into());
        }
        objects.push(GitObject::new(spec.kind, body.to_vec())?);
        cursor = body_end + 1;
    }
    if cursor != raw.len() {
        return Err(std::io::Error::other("Git returned unexpected object bytes").into());
    }
    Ok(objects)
}

fn parse_kind(kind: &str) -> Result<GitObjectKind, Box<dyn Error>> {
    match kind {
        "blob" => Ok(GitObjectKind::Blob),
        "tree" => Ok(GitObjectKind::Tree),
        "commit" => Ok(GitObjectKind::Commit),
        "tag" => Ok(GitObjectKind::Tag),
        _ => Err(std::io::Error::other(format!("unsupported Git object kind {kind}")).into()),
    }
}

const fn kind_name(kind: GitObjectKind) -> &'static str {
    match kind {
        GitObjectKind::Blob => "blob",
        GitObjectKind::Tree => "tree",
        GitObjectKind::Commit => "commit",
        GitObjectKind::Tag => "tag",
    }
}

fn object_id_input(ids: &[GitObjectId]) -> Vec<u8> {
    let mut input = ids
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        .into_bytes();
    input.push(b'\n');
    input
}

fn git(
    repository: &Path,
    arguments: &[&str],
    input: Option<&[u8]>,
    action: &str,
) -> Result<String, Box<dyn Error>> {
    let bytes = git_bytes(repository, arguments, input.unwrap_or_default(), action)?;
    String::from_utf8(bytes).map_err(Into::into)
}

fn git_bytes(
    repository: &Path,
    arguments: &[&str],
    input: &[u8],
    action: &str,
) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut child = ProcessCommand::new("git")
        .arg("-C")
        .arg(repository)
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| std::io::Error::other("could not open Git stdin"))?;
    let input = input.to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let output = child.wait_with_output()?;
    let write_result = writer
        .join()
        .map_err(|_| std::io::Error::other("Git input writer panicked"))?;
    if !output.status.success() {
        return Err(std::io::Error::other(format!(
            "could not {action}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
        .into());
    }
    write_result?;
    Ok(output.stdout)
}

#[cfg(test)]
#[path = "repository_import/tests.rs"]
mod tests;

#[path = "repository_import/git_command.rs"]
mod git_command;

#[path = "repository_import/identity.rs"]
mod identity;

#[path = "repository_import/partial_clone.rs"]
mod partial_clone;
