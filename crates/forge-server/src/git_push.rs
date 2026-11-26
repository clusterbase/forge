use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    time::Duration,
};

use forge_core::{GitObjectId, GitRefName, MAX_SEGMENT_BYTES};
use forge_git::{PackObject, ReceivePackRequest, decode_receive_pack};
use forge_objects::{GitObject, ObjectStoreError, SegmentError, validate_segment};
use forge_postgres::{
    ObjectLookupError, PublishRefUpdate, PublishedObjectLocation, find_published_objects,
};
use thiserror::Error;
use tokio_postgres::Client;
use uuid::Uuid;

use crate::storage::ImmutableStore;

const MAX_THIN_PACK_SEGMENTS: usize = 16;

pub(super) struct PreparedPush {
    pub(super) updates: Vec<PublishRefUpdate>,
    pub(super) objects: Vec<GitObject>,
}

#[derive(Debug, Error)]
pub(super) enum PushPreparationError {
    #[error(transparent)]
    Request(#[from] forge_git::ReceivePackError),
    #[error(transparent)]
    Pack(#[from] forge_git::PackDecodeError),
    #[error(transparent)]
    Object(#[from] SegmentError),
    #[error("branch refs must target a commit")]
    BranchTargetNotCommit,
}

pub(super) fn prepare_push(
    body: &[u8],
    bases: &[PackObject<'_>],
) -> Result<PreparedPush, PushPreparationError> {
    let request = ReceivePackRequest::parse(body)?;
    let objects = if request.pack().is_empty() {
        Vec::new()
    } else {
        decode_receive_pack(request.pack(), bases)?
            .into_iter()
            .map(|object| {
                let (kind, body) = object.into_kind_and_body();
                GitObject::new(kind, body)
            })
            .collect::<Result<Vec<_>, _>>()?
    };
    let updates = request
        .commands()
        .iter()
        .map(|command| {
            if let Some(target) = command.new_object_id() {
                validate_received_ref_target(command.name(), target, &objects)?;
            }
            Ok(PublishRefUpdate {
                ref_name: command.name().clone(),
                expected_object_id: command.expected_object_id(),
                new_object_id: command.new_object_id(),
            })
        })
        .collect::<Result<Vec<_>, PushPreparationError>>()?;
    Ok(PreparedPush { updates, objects })
}

pub(super) fn validate_received_ref_target(
    name: &GitRefName,
    target: GitObjectId,
    objects: &[GitObject],
) -> Result<(), PushPreparationError> {
    let kind = objects
        .iter()
        .find(|object| *object.id() == target)
        .map(GitObject::kind);
    if name.as_str().starts_with("refs/heads/")
        && kind.is_some_and(|kind| kind != forge_core::GitObjectKind::Commit)
    {
        return Err(PushPreparationError::BranchTargetNotCommit);
    }
    Ok(())
}

pub(super) async fn load_thin_pack_bases<S: ImmutableStore>(
    client: &Client,
    authority: &S,
    repository_id: Uuid,
    object_ids: &[GitObjectId],
    deadline: Duration,
) -> Result<Vec<GitObject>, ThinPackBaseError> {
    within_deadline(
        deadline,
        load_thin_pack_bases_inner(client, authority, repository_id, object_ids),
    )
    .await
}

async fn within_deadline<T>(
    deadline: Duration,
    work: impl Future<Output = Result<T, ThinPackBaseError>>,
) -> Result<T, ThinPackBaseError> {
    tokio::time::timeout(deadline, work)
        .await
        .map_err(|_| ThinPackBaseError::TimedOut)?
}

async fn load_thin_pack_bases_inner<S: ImmutableStore>(
    client: &Client,
    authority: &S,
    repository_id: Uuid,
    object_ids: &[GitObjectId],
) -> Result<Vec<GitObject>, ThinPackBaseError> {
    let expected = object_ids.iter().copied().collect::<BTreeSet<_>>();
    if expected.len() != object_ids.len() {
        return Err(ThinPackBaseError::InvalidRequest);
    }
    let locations = find_published_objects(client, repository_id, object_ids).await?;
    let locations = locations
        .into_iter()
        .map(BaseLocation::from)
        .collect::<Vec<_>>();
    let segments = plan_segment_reads(&expected, locations)?;

    let mut bases = Vec::with_capacity(expected.len());
    for (key, segment) in segments {
        let maximum = usize::try_from(segment.length).map_err(|_| ThinPackBaseError::TooLarge)?;
        let bytes = authority.read(&key, maximum).await?;
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) != segment.length {
            return Err(ThinPackBaseError::InvalidSegment);
        }
        let index = validate_segment(&bytes)?;
        for catalog in segment.objects {
            let location = index
                .locate(&catalog.object_id)
                .ok_or(ThinPackBaseError::InvalidSegment)?;
            if location.kind() != catalog.kind
                || location.range().start != catalog.byte_offset
                || location.len() != catalog.byte_length
            {
                return Err(ThinPackBaseError::InvalidCatalog);
            }
            let range = location.range();
            let start =
                usize::try_from(range.start).map_err(|_| ThinPackBaseError::InvalidSegment)?;
            let end = usize::try_from(range.end).map_err(|_| ThinPackBaseError::InvalidSegment)?;
            let body = bytes
                .get(start..end)
                .ok_or(ThinPackBaseError::InvalidSegment)?
                .to_vec();
            let object = GitObject::new(location.kind(), body)?;
            if *object.id() != catalog.object_id {
                return Err(ThinPackBaseError::InvalidSegment);
            }
            bases.push(object);
        }
    }
    bases.sort_unstable_by_key(|object| *object.id());
    Ok(bases)
}

fn plan_segment_reads(
    expected: &BTreeSet<GitObjectId>,
    locations: Vec<BaseLocation>,
) -> Result<BTreeMap<String, SegmentBases>, ThinPackBaseError> {
    if locations.is_empty()
        || locations
            .iter()
            .any(|location| !expected.contains(&location.object_id))
    {
        return Err(ThinPackBaseError::Missing);
    }

    let mut segments: BTreeMap<String, SegmentBases> = BTreeMap::new();
    let mut total_segment_bytes = 0_u64;
    for location in locations {
        let key = location.object_key.clone();
        if !segments.contains_key(&key) && segments.len() >= MAX_THIN_PACK_SEGMENTS {
            return Err(ThinPackBaseError::TooManySegments);
        }
        let segment = match segments.entry(key) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                total_segment_bytes = total_segment_bytes
                    .checked_add(location.segment_length)
                    .ok_or(ThinPackBaseError::TooLarge)?;
                if total_segment_bytes > MAX_SEGMENT_BYTES {
                    return Err(ThinPackBaseError::TooLarge);
                }
                entry.insert(SegmentBases {
                    length: location.segment_length,
                    objects: Vec::new(),
                })
            }
        };
        if segment.length != location.segment_length {
            return Err(ThinPackBaseError::InvalidCatalog);
        }
        segment.objects.push(location);
    }
    Ok(segments)
}

struct SegmentBases {
    length: u64,
    objects: Vec<BaseLocation>,
}

struct BaseLocation {
    object_id: GitObjectId,
    object_key: String,
    segment_length: u64,
    byte_offset: u64,
    byte_length: u64,
    kind: forge_core::GitObjectKind,
}

impl From<(GitObjectId, PublishedObjectLocation)> for BaseLocation {
    fn from((object_id, location): (GitObjectId, PublishedObjectLocation)) -> Self {
        Self {
            object_id,
            object_key: location.object_key().to_owned(),
            segment_length: location.segment_length(),
            byte_offset: location.byte_offset(),
            byte_length: location.byte_length(),
            kind: location.kind(),
        }
    }
}

#[derive(Debug, Error)]
pub(super) enum ThinPackBaseError {
    #[error("thin pack named duplicate base objects")]
    InvalidRequest,
    #[error("thin pack base is not published in this repository")]
    Missing,
    #[error("thin pack bases exceed the bounded segment-read budget")]
    TooLarge,
    #[error("thin pack bases require too many segment reads")]
    TooManySegments,
    #[error("thin pack base loading exceeded its deadline")]
    TimedOut,
    #[error("published thin-pack base catalog is invalid")]
    InvalidCatalog,
    #[error("published thin-pack base segment is invalid")]
    InvalidSegment,
    #[error("published-object lookup failed: {0}")]
    Lookup(#[from] ObjectLookupError),
    #[error("thin-pack base read failed: {0}")]
    Authority(#[from] ObjectStoreError),
    #[error("thin-pack base segment validation failed: {0}")]
    Segment(#[from] SegmentError),
}

impl ThinPackBaseError {
    pub(super) const fn is_request_rejection(&self) -> bool {
        matches!(
            self,
            Self::InvalidRequest | Self::Missing | Self::TooLarge | Self::TooManySegments
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planner_accepts_published_subset_and_rejects_seventeenth_segment() {
        let root = GitObjectId::from_sha1([1; 20]);
        let incoming = GitObjectId::from_sha1([2; 20]);
        let expected = BTreeSet::from([root, incoming]);
        let one = vec![base_location(root, 0)];
        assert!(matches!(
            plan_segment_reads(&expected, one),
            Ok(segments) if segments.len() == 1
        ));

        let locations = (0..=MAX_THIN_PACK_SEGMENTS)
            .map(|index| {
                let byte = u8::try_from(index).unwrap_or(0);
                base_location(GitObjectId::from_sha1([byte; 20]), index)
            })
            .collect::<Vec<_>>();
        let expected = locations
            .iter()
            .map(|location| location.object_id)
            .collect();
        assert!(matches!(
            plan_segment_reads(&expected, locations),
            Err(ThinPackBaseError::TooManySegments)
        ));
    }

    #[test]
    fn base_loading_deadline_cancels_stalled_work() -> Result<(), ThinPackBaseError> {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .map_err(|_| ThinPackBaseError::TimedOut)?
            .block_on(async {
                let stalled = std::future::pending::<Result<(), ThinPackBaseError>>();
                assert!(matches!(
                    within_deadline(Duration::ZERO, stalled).await,
                    Err(ThinPackBaseError::TimedOut)
                ));
                Ok(())
            })
    }

    fn base_location(object_id: GitObjectId, segment: usize) -> BaseLocation {
        BaseLocation {
            object_id,
            object_key: format!("segments/{segment}"),
            segment_length: 1,
            byte_offset: 0,
            byte_length: 1,
            kind: forge_core::GitObjectKind::Blob,
        }
    }
}
