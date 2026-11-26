use std::sync::Arc;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use forge_core::{GitObjectId, GitObjectKind, GitRefName};
use forge_objects::{ParsedCommit, parse_commit};
use forge_postgres::{find_published_ref, find_published_ref_at_generation};
use forge_protocol::v1::{CommitSummary, ListCommitsResponse};
use hmac::{Hmac, KeyInit as _, Mac as _};
use prost::Message as _;
use sha2::Sha256;
use tokio_postgres::Client;
use tonic::Status;
use uuid::Uuid;

use crate::{
    ObjectReader,
    source_service::{MAX_SOURCE_RESPONSE_BYTES, SourceAdmission, map_object_read_error},
    storage::ImmutableStore,
};

const DEFAULT_PAGE_SIZE: u32 = 30;
const MAX_PAGE_SIZE: u32 = 100;
const MAX_PAGE_TOKEN_BYTES: usize = 256;

struct Cursor {
    generation: i64,
    head_commit_id: GitObjectId,
    next_commit_id: GitObjectId,
}

struct HistorySnapshot {
    head_commit_id: GitObjectId,
    generation: i64,
    next_commit_id: Option<GitObjectId>,
}

pub(super) struct HistorySource<'a, S> {
    database: &'a Client,
    authority: &'a S,
    object_reader: &'a ObjectReader,
    repository_id: Uuid,
    cursor_key: &'a [u8; 32],
}

impl<'a, S> HistorySource<'a, S> {
    pub(super) const fn new(
        database: &'a Client,
        authority: &'a S,
        object_reader: &'a ObjectReader,
        repository_id: Uuid,
        cursor_key: &'a [u8; 32],
    ) -> Self {
        Self {
            database,
            authority,
            object_reader,
            repository_id,
            cursor_key,
        }
    }
}

pub(super) async fn read_commit_history<S>(
    source: HistorySource<'_, S>,
    ref_name: GitRefName,
    page_token: &str,
    requested_page_size: u32,
    admission: Arc<SourceAdmission>,
) -> Result<ListCommitsResponse, Status>
where
    S: ImmutableStore + Send + Sync + 'static,
{
    let page_size = page_size(requested_page_size)?;
    let snapshot = resolve_snapshot(&source, &ref_name, page_token).await?;
    let HistorySnapshot {
        head_commit_id,
        generation,
        mut next_commit_id,
    } = snapshot;

    let mut response = ListCommitsResponse {
        ref_name: ref_name.as_str().to_owned(),
        head_commit_id: head_commit_id.to_string(),
        generation,
        commits: Vec::with_capacity(page_size),
        next_page_token: String::new(),
    };
    while response.commits.len() < page_size {
        let Some(commit_id) = next_commit_id else {
            break;
        };
        let commit = load_commit(&source, commit_id, &admission).await?;
        next_commit_id = commit.parent_ids().first().copied();
        response.commits.push(commit_summary(commit_id, &commit));
        response.next_page_token = next_commit_id
            .map(|next_commit_id| {
                encode_cursor(
                    &Cursor {
                        generation,
                        head_commit_id,
                        next_commit_id,
                    },
                    source.repository_id,
                    &ref_name,
                    source.cursor_key,
                )
            })
            .transpose()?
            .unwrap_or_default();
        if response.encoded_len() > MAX_SOURCE_RESPONSE_BYTES {
            response.commits.pop();
            response.next_page_token = encode_cursor(
                &Cursor {
                    generation,
                    head_commit_id,
                    next_commit_id: commit_id,
                },
                source.repository_id,
                &ref_name,
                source.cursor_key,
            )?;
            if response.commits.is_empty() {
                return Err(Status::resource_exhausted(
                    "one commit exceeds the source-query size limit",
                ));
            }
            break;
        }
    }
    drop(admission);
    Ok(response)
}

async fn resolve_snapshot<S>(
    source: &HistorySource<'_, S>,
    ref_name: &GitRefName,
    page_token: &str,
) -> Result<HistorySnapshot, Status>
where
    S: ImmutableStore + Send + Sync + 'static,
{
    let cursor = decode_cursor(
        page_token,
        source.repository_id,
        ref_name,
        source.cursor_key,
    )?;
    if let Some(cursor) = cursor {
        let published = find_published_ref_at_generation(
            source.database,
            source.repository_id,
            ref_name,
            cursor.generation,
        )
        .await
        .map_err(|_| Status::internal("repository history snapshot lookup failed"))?
        .filter(|published| published.object_id() == cursor.head_commit_id)
        .ok_or_else(|| Status::invalid_argument("page_token is invalid"))?;
        return Ok(HistorySnapshot {
            head_commit_id: published.object_id(),
            generation: published.generation(),
            next_commit_id: Some(cursor.next_commit_id),
        });
    }
    let published = find_published_ref(source.database, source.repository_id, ref_name)
        .await
        .map_err(|_| Status::internal("repository ref lookup failed"))?
        .ok_or_else(|| Status::not_found("branch was not found"))?;
    Ok(HistorySnapshot {
        head_commit_id: published.object_id(),
        generation: published.generation(),
        next_commit_id: Some(published.object_id()),
    })
}

async fn load_commit<S>(
    source: &HistorySource<'_, S>,
    commit_id: GitObjectId,
    admission: &Arc<SourceAdmission>,
) -> Result<ParsedCommit, Status>
where
    S: ImmutableStore + Send + Sync + 'static,
{
    let (kind, bytes) = source
        .object_reader
        .read_published_parts_from(
            source.database,
            source.authority,
            source.repository_id,
            commit_id,
        )
        .await
        .map_err(|error| map_object_read_error(&error, "commit"))?;
    if kind != GitObjectKind::Commit {
        return Err(Status::data_loss(
            "published commit history contains a non-commit object",
        ));
    }
    let parsing_admission = Arc::clone(admission);
    tokio::task::spawn_blocking(move || {
        let _admission = parsing_admission;
        parse_commit(&bytes).map_err(|_| Status::data_loss("published commit could not be decoded"))
    })
    .await
    .map_err(|_| Status::internal("commit parser stopped unexpectedly"))?
}

fn page_size(requested: u32) -> Result<usize, Status> {
    let requested = if requested == 0 {
        DEFAULT_PAGE_SIZE
    } else {
        requested
    };
    if requested > MAX_PAGE_SIZE {
        return Err(Status::invalid_argument(format!(
            "page_size exceeds maximum {MAX_PAGE_SIZE}"
        )));
    }
    usize::try_from(requested).map_err(|_| Status::internal("commit page size is invalid"))
}

fn encode_cursor(
    cursor: &Cursor,
    repository_id: Uuid,
    ref_name: &GitRefName,
    key: &[u8; 32],
) -> Result<String, Status> {
    let payload = format!(
        "1:{}:{}:{}",
        cursor.generation, cursor.head_commit_id, cursor.next_commit_id
    );
    let signature = cursor_signature(payload.as_bytes(), repository_id, ref_name, key)?;
    Ok(format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(payload),
        URL_SAFE_NO_PAD.encode(signature)
    ))
}

fn decode_cursor(
    token: &str,
    repository_id: Uuid,
    ref_name: &GitRefName,
    key: &[u8; 32],
) -> Result<Option<Cursor>, Status> {
    if token.is_empty() {
        return Ok(None);
    }
    if token.len() > MAX_PAGE_TOKEN_BYTES {
        return Err(Status::invalid_argument("page_token is invalid"));
    }
    let (payload, signature) = token
        .split_once('.')
        .ok_or_else(|| Status::invalid_argument("page_token is invalid"))?;
    let decoded = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| Status::invalid_argument("page_token is invalid"))?;
    let signature = URL_SAFE_NO_PAD
        .decode(signature)
        .map_err(|_| Status::invalid_argument("page_token is invalid"))?;
    let mut mac = cursor_mac(repository_id, ref_name, key)?;
    mac.update(&decoded);
    mac.verify_slice(&signature)
        .map_err(|_| Status::invalid_argument("page_token is invalid"))?;
    let decoded = std::str::from_utf8(&decoded)
        .map_err(|_| Status::invalid_argument("page_token is invalid"))?;
    let mut fields = decoded.split(':');
    if fields.next() != Some("1") {
        return Err(Status::invalid_argument("page_token is invalid"));
    }
    let generation = fields
        .next()
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|value| *value > 0)
        .ok_or_else(|| Status::invalid_argument("page_token is invalid"))?;
    let head_commit_id = parse_cursor_id(fields.next())?;
    let next_commit_id = parse_cursor_id(fields.next())?;
    if fields.next().is_some() {
        return Err(Status::invalid_argument("page_token is invalid"));
    }
    Ok(Some(Cursor {
        generation,
        head_commit_id,
        next_commit_id,
    }))
}

fn cursor_signature(
    payload: &[u8],
    repository_id: Uuid,
    ref_name: &GitRefName,
    key: &[u8; 32],
) -> Result<[u8; 32], Status> {
    let mut mac = cursor_mac(repository_id, ref_name, key)?;
    mac.update(payload);
    Ok(mac.finalize().into_bytes().into())
}

fn cursor_mac(
    repository_id: Uuid,
    ref_name: &GitRefName,
    key: &[u8; 32],
) -> Result<Hmac<Sha256>, Status> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key)
        .map_err(|_| Status::internal("history cursor key is invalid"))?;
    mac.update(repository_id.as_bytes());
    mac.update(&[0]);
    mac.update(ref_name.as_str().as_bytes());
    mac.update(&[0]);
    Ok(mac)
}

fn parse_cursor_id(value: Option<&str>) -> Result<GitObjectId, Status> {
    value
        .and_then(|value| value.parse::<GitObjectId>().ok())
        .ok_or_else(|| Status::invalid_argument("page_token is invalid"))
}

fn commit_summary(commit_id: GitObjectId, commit: &ParsedCommit) -> CommitSummary {
    CommitSummary {
        commit_id: commit_id.to_string(),
        parent_ids: commit
            .parent_ids()
            .iter()
            .map(ToString::to_string)
            .collect(),
        author: Some(super::source_service::signature(commit.author())),
        committer: Some(super::source_service::signature(commit.committer())),
        message: commit.message().to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_is_authenticated_and_bound_to_repository_and_ref()
    -> Result<(), Box<dyn std::error::Error>> {
        let repository_id = Uuid::from_u128(1);
        let other_repository_id = Uuid::from_u128(2);
        let ref_name = GitRefName::new("refs/heads/main".to_owned())?;
        let other_ref = GitRefName::new("refs/heads/other".to_owned())?;
        let key = [7; 32];
        let cursor = Cursor {
            generation: 3,
            head_commit_id: "1111111111111111111111111111111111111111".parse()?,
            next_commit_id: "2222222222222222222222222222222222222222".parse()?,
        };
        let token = encode_cursor(&cursor, repository_id, &ref_name, &key)?;

        assert!(decode_cursor(&token, repository_id, &ref_name, &key)?.is_some());
        assert!(decode_cursor(&token, other_repository_id, &ref_name, &key).is_err());
        assert!(decode_cursor(&token, repository_id, &other_ref, &key).is_err());

        let mut altered = token.into_bytes();
        let index = altered.len() / 2;
        altered[index] = if altered[index] == b'A' { b'B' } else { b'A' };
        let altered = String::from_utf8(altered)?;
        assert!(decode_cursor(&altered, repository_id, &ref_name, &key).is_err());
        Ok(())
    }
}
