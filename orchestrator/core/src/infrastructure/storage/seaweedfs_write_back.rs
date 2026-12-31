// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The write-back queue's filer requests (ADR-036 Updates, storage step 4)
//!
//! Each queued entry becomes one `CreateEntryRequest` on the filer's
//! `StreamMutateEntry` stream (SeaweedFS 4.55):
//!
//! - its parent is not looked up (`skip_check_parent_directory`): the queue
//!   sends a directory before anything in it, and the filer orders a
//!   directory's create before the creates under it;
//! - it is stamped `aegis-lease-epoch = E` and refused, under the filer's
//!   per-path lock, if the entry there carries any of the next
//!   [`FENCED_EPOCHS`] epochs (`IF_EXTENDED_NOT_EQUAL`, which holds for an
//!   absent entry);
//! - the store write is durable before the answer (`fsync`).
//!
//! A refusal by the condition is [`Applied::Fenced`]; any other error is
//! [`Applied::Failed`].
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure
//! - **Purpose:** Map the write-back queue's batch onto the filer's gRPC

use prost::Message;

use super::seaweedfs_chunks::filer_pb::{
    self, stream_mutate_entry_request, write_condition, CreateEntryRequest, Entry, FileChunk,
    FilerError, FuseAttributes, StreamMutateEntryRequest, StreamMutateEntryResponse,
    WriteCondition,
};
use crate::domain::storage::{volume_file_mode, StorageError};
use crate::domain::volume_lease::LeaseEpoch;
use crate::domain::write_back::{
    Applied, Content, Mutation, UploadedChunk, EPOCH_KEY, FENCED_EPOCHS,
};

/// Go's `os.ModeDir`, which the filer keeps in a directory's mode.
const MODE_DIR: u32 = 1 << 31;

/// The chunk the filer stored, kept opaque by the queue.
pub(crate) fn uploaded(chunk: FileChunk) -> UploadedChunk {
    UploadedChunk {
        offset: chunk.offset as u64,
        size: chunk.size,
        stored: chunk.encode_to_vec(),
    }
}

fn split(path: &str) -> Result<(&str, &str), StorageError> {
    match path.trim_end_matches('/').rsplit_once('/') {
        Some((dir, name)) if !name.is_empty() => Ok((if dir.is_empty() { "/" } else { dir }, name)),
        _ => Err(StorageError::InvalidPath(path.to_string())),
    }
}

/// The filer's own chunks behind `chunks`.
fn stored(chunks: &[UploadedChunk]) -> Result<Vec<FileChunk>, StorageError> {
    chunks
        .iter()
        .map(|c| {
            FileChunk::decode(c.stored.as_slice())
                .map_err(|e| StorageError::Serialization(format!("a stored chunk: {e}")))
        })
        .collect()
}

/// The entry of a new file at `path`, made of `pieces`.
pub(crate) fn file_of(
    path: &str,
    mode: u32,
    pieces: &[UploadedChunk],
) -> Result<Entry, StorageError> {
    let (_, name) = split(path)?;
    let now = chrono::Utc::now().timestamp();
    let ends = pieces.iter().map(|piece| piece.offset + piece.size);
    Ok(Entry {
        name: name.to_string(),
        chunks: stored(pieces)?,
        attributes: Some(FuseAttributes {
            file_size: ends.max().unwrap_or(0),
            mtime: now,
            crtime: now,
            file_mode: volume_file_mode(mode),
            ..Default::default()
        }),
        ..Default::default()
    })
}

/// The condition that refuses an entry holding any of the next epochs.
pub(crate) fn fence(epoch: LeaseEpoch) -> WriteCondition {
    WriteCondition {
        clauses: (1..=FENCED_EPOCHS)
            .map(|ahead| write_condition::Clause {
                kind: write_condition::Kind::IfExtendedNotEqual as i32,
                ext_key: EPOCH_KEY.to_string(),
                ext_value: (epoch.0 + ahead).to_string(),
                ..Default::default()
            })
            .collect(),
    }
}

/// The request that writes `mutation` under `epoch`, as request `id`.
pub(crate) fn request(
    id: u64,
    epoch: LeaseEpoch,
    mutation: &Mutation,
) -> Result<StreamMutateEntryRequest, StorageError> {
    let (directory, name) = split(mutation.path())?;
    let mut entry = Entry {
        name: name.to_string(),
        ..Default::default()
    };
    entry
        .extended
        .insert(EPOCH_KEY.to_string(), epoch.0.to_string().into_bytes());
    match mutation {
        Mutation::Directory { mtime, .. } => {
            entry.is_directory = true;
            entry.attributes = Some(FuseAttributes {
                mtime: *mtime,
                crtime: *mtime,
                file_mode: MODE_DIR | 0o755,
                ..Default::default()
            });
        }
        Mutation::File {
            mode,
            mtime,
            content,
            ..
        } => {
            let file_size = match content {
                Content::Inline(data) => {
                    entry.content = data.clone();
                    data.len() as u64
                }
                Content::Chunks { size, chunks } => {
                    entry.chunks = stored(chunks)?;
                    *size
                }
            };
            entry.attributes = Some(FuseAttributes {
                file_size,
                mtime: *mtime,
                crtime: *mtime,
                file_mode: volume_file_mode(*mode),
                ..Default::default()
            });
        }
    }
    Ok(StreamMutateEntryRequest {
        request_id: id,
        request: Some(stream_mutate_entry_request::Request::CreateRequest(
            CreateEntryRequest {
                directory: directory.to_string(),
                entry: Some(entry),
                skip_check_parent_directory: true,
                condition: Some(fence(epoch)),
                fsync: true,
                ..Default::default()
            },
        )),
    })
}

/// What became of one mutation, by its answer.
pub(crate) fn applied(response: &StreamMutateEntryResponse) -> Applied {
    if let Some(filer_pb::stream_mutate_entry_response::Response::CreateResponse(create)) =
        &response.response
    {
        if create.error_code == FilerError::PreconditionFailed as i32 {
            return Applied::Fenced;
        }
        if !create.error.is_empty() {
            return Applied::Failed(create.error.clone());
        }
    }
    if response.error.is_empty() {
        Applied::Done
    } else {
        Applied::Failed(response.error.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use filer_pb::stream_mutate_entry_response::Response;
    use filer_pb::CreateEntryResponse;

    fn create(req: StreamMutateEntryRequest) -> CreateEntryRequest {
        match req.request {
            Some(stream_mutate_entry_request::Request::CreateRequest(c)) => c,
            other => panic!("a create: {other:?}"),
        }
    }

    #[test]
    fn a_file_is_one_create_stamped_and_fenced_with_its_content() {
        let mutation = Mutation::File {
            path: "/v/d/f.txt".into(),
            mode: 0o100644,
            mtime: 1_700_000_000,
            content: Content::Inline(b"hi".to_vec()),
        };
        let req = request(7, LeaseEpoch(41), &mutation).unwrap();
        assert_eq!(req.request_id, 7);
        let c = create(req);
        assert_eq!(c.directory, "/v/d");
        assert!(c.skip_check_parent_directory && c.fsync && !c.o_excl);
        let entry = c.entry.unwrap();
        assert_eq!(entry.name, "f.txt");
        assert_eq!(entry.content, b"hi");
        assert_eq!(entry.extended[EPOCH_KEY], b"41");
        let attrs = entry.attributes.unwrap();
        assert_eq!((attrs.file_size, attrs.file_mode), (2, 0o644));
        let values: Vec<String> = c
            .condition
            .unwrap()
            .clauses
            .into_iter()
            .map(|cl| {
                assert_eq!(cl.kind, write_condition::Kind::IfExtendedNotEqual as i32);
                assert_eq!(cl.ext_key, EPOCH_KEY);
                cl.ext_value
            })
            .collect();
        assert_eq!(values, (42..=49).map(|e| e.to_string()).collect::<Vec<_>>());
    }

    #[test]
    fn a_file_of_chunks_carries_the_chunks_stored() {
        let chunk = FileChunk {
            file_id: "3,01637037d6".into(),
            offset: 0,
            size: 5000,
            ..Default::default()
        };
        let mutation = Mutation::File {
            path: "/v/big".into(),
            mode: 0o644,
            mtime: 1,
            content: Content::Chunks {
                size: 5000,
                chunks: vec![uploaded(chunk.clone())],
            },
        };
        let entry = create(request(0, LeaseEpoch(1), &mutation).unwrap())
            .entry
            .unwrap();
        assert_eq!(entry.chunks, vec![chunk]);
        assert!(entry.content.is_empty());
        assert_eq!(entry.attributes.unwrap().file_size, 5000);
    }

    #[test]
    fn a_file_of_pieces_holds_each_and_ends_where_the_last_one_does() {
        let chunk = |offset: i64, size: u64| FileChunk {
            file_id: "3,01637037d6".into(),
            offset,
            size,
            ..Default::default()
        };
        let chunks = vec![chunk(0, 4000), chunk(4000, 7)];
        let pieces: Vec<UploadedChunk> = chunks.iter().cloned().map(uploaded).collect();
        let entry = file_of("/v/entries/e/0.tar", 0o600, &pieces).unwrap();
        assert_eq!(entry.name, "0.tar");
        assert_eq!(entry.chunks, chunks);
        let attributes = entry.attributes.unwrap();
        assert_eq!((attributes.file_size, attributes.file_mode), (4007, 0o644));
    }

    /// ITEM-1418: a queued file's create entry keeps its mode as one of
    /// git's two, never a setuid, setgid or sticky bit (ADR-036 Update
    /// `file-modes-2026-12-22`, M4).
    #[test]
    fn a_files_create_entry_keeps_only_gits_two_modes() {
        for (mode, kept) in [(0o100755, 0o755), (0o104755, 0o755), (0o100660, 0o644)] {
            let mutation = Mutation::File {
                path: "/v/run.sh".into(),
                mode,
                mtime: 1,
                content: Content::Inline(Vec::new()),
            };
            let entry = create(request(0, LeaseEpoch(1), &mutation).unwrap())
                .entry
                .unwrap();
            assert_eq!(entry.attributes.unwrap().file_mode, kept, "mode {mode:o}");
        }
    }

    #[test]
    fn a_directory_is_a_create_with_the_directory_mode() {
        let mutation = Mutation::Directory {
            path: "/v/d".into(),
            mtime: 1,
        };
        let entry = create(request(0, LeaseEpoch(1), &mutation).unwrap())
            .entry
            .unwrap();
        assert!(entry.is_directory);
        assert_eq!(entry.attributes.unwrap().file_mode, MODE_DIR | 0o755);
    }

    #[test]
    fn a_refusal_by_the_condition_is_fenced_and_any_other_error_failed() {
        let answer = |code: FilerError, error: &str| StreamMutateEntryResponse {
            is_last: true,
            response: Some(Response::CreateResponse(CreateEntryResponse {
                error: error.into(),
                error_code: code as i32,
                ..Default::default()
            })),
            error: error.into(),
            ..Default::default()
        };
        assert_eq!(applied(&answer(FilerError::Ok, "")), Applied::Done);
        assert_eq!(
            applied(&answer(FilerError::PreconditionFailed, "precondition")),
            Applied::Fenced
        );
        assert!(matches!(
            applied(&answer(FilerError::ExistingIsDirectory, "is a directory")),
            Applied::Failed(_)
        ));
    }
}
