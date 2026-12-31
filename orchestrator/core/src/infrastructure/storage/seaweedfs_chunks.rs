// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Chunk-level writes through the SeaweedFS filer's gRPC
//!
//! The filer's HTTP API writes a file by offset (`PUT <path>?offset=N`) for
//! every offset but 0: a request whose first chunk starts at 0 replaces the
//! whole entry (`weed/server/filer_server_handlers_write_autochunk.go`,
//! `saveMetaData`: `isOffsetWrite := … fileChunks[0].Offset > 0`). Two
//! operations need what that API cannot give, and take it here the way
//! `weed mount` does, by the entry's chunks:
//!
//! - a write at offset 0 into a longer file (git's `index-pack --fix-thin`
//!   rewrites a pack's header there): the data goes to a volume server as one
//!   chunk, and the entry gains that chunk, newer than every chunk it holds,
//!   so a read sees the new bytes over `[0, len)` and the old ones after;
//! - a truncate to a length above 0 and below the file's: the chunks past the
//!   length are dropped and the one across it is clipped.
//!
//! Neither reads the file's content. The entry is replaced with
//! `UpdateEntry` under `IF_ENTRY_EQUAL` against the entry as it was read, so
//! a write that raced it is never lost: the whole step is tried again.
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure
//! - **Purpose:** Chunk-level writes the SeaweedFS filer's HTTP API cannot
//!   express (AEGIS ADR-036)

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::Client;
use serde::Deserialize;
use tokio::sync::OnceCell;
use tonic::transport::{Channel, Endpoint};

use crate::domain::storage::StorageError;

/// The SeaweedFS filer's gRPC types and client, from the vendored
/// `proto/seaweedfs/filer.proto` (SeaweedFS 4.55, Apache License 2.0).
#[allow(clippy::all, dead_code, missing_docs, rustdoc::all)]
pub mod filer_pb {
    tonic::include_proto!("filer_pb");
}

use filer_pb::seaweed_filer_client::SeaweedFilerClient;
use filer_pb::write_condition::{Clause, Kind};
use filer_pb::{
    AssignVolumeRequest, CreateEntryRequest, Entry, FileChunk, FileId, LookupDirectoryEntryRequest,
    UpdateEntryRequest, WriteCondition,
};

/// How many times a chunk step is tried when the entry changed under it.
const ENTRY_CHANGED_ATTEMPTS: usize = 4;

/// The filer's gRPC port is its HTTP port plus this, SeaweedFS's convention
/// (`weed filer -port.grpc`, default `port + 10000`).
const GRPC_PORT_OFFSET: u16 = 10000;

/// What a chunk step could not do, for the adapter to act on.
#[derive(Debug)]
pub(crate) enum ChunkStepError {
    /// The filer holds no entry at the path.
    NotFound,
    /// The entry's content is not held in chunks the step can rewrite
    /// (inline content, a hard link, a remote entry, or a chunk manifest
    /// for a clip); the caller takes the HTTP path instead.
    NotChunked(&'static str),
    /// Anything else, as the storage error the caller returns.
    Storage(StorageError),
}

impl From<StorageError> for ChunkStepError {
    fn from(e: StorageError) -> Self {
        ChunkStepError::Storage(e)
    }
}

/// The filer's gRPC, opened on first use.
pub(crate) struct FilerChunks {
    endpoint: String,
    channel: OnceCell<Channel>,
    http: Client,
}

impl FilerChunks {
    /// The filer at `filer_url` (`http://host:port`), whose gRPC listens at
    /// `port + 10000`; `None` when the URL names no host and port.
    pub(crate) fn for_filer_url(filer_url: &str, http: Client) -> Option<Self> {
        let url = reqwest::Url::parse(filer_url).ok()?;
        let host = url.host_str()?;
        let port = url.port_or_known_default()?;
        let grpc_port = port.checked_add(GRPC_PORT_OFFSET)?;
        Some(Self {
            endpoint: format!("http://{host}:{grpc_port}"),
            channel: OnceCell::new(),
            http,
        })
    }

    /// The filer's gRPC endpoint, `http://host:port`.
    pub(crate) fn endpoint(&self) -> &str {
        &self.endpoint
    }

    async fn client(&self) -> Result<SeaweedFilerClient<Channel>, StorageError> {
        let channel = self
            .channel
            .get_or_try_init(|| async {
                Endpoint::from_shared(self.endpoint.clone())
                    .map_err(|e| {
                        StorageError::Unavailable(format!("filer gRPC {}: {e}", self.endpoint))
                    })?
                    .connect_timeout(Duration::from_secs(5))
                    .timeout(Duration::from_secs(30))
                    .connect()
                    .await
                    .map_err(|e| {
                        StorageError::Unavailable(format!("filer gRPC {}: {e}", self.endpoint))
                    })
            })
            .await?;
        Ok(SeaweedFilerClient::new(channel.clone()))
    }

    /// The entry at `path`, or `NotFound`.
    async fn lookup(
        &self,
        client: &mut SeaweedFilerClient<Channel>,
        path: &str,
    ) -> Result<Entry, ChunkStepError> {
        let (directory, name) = split_path(path)?;
        match client
            .lookup_directory_entry(LookupDirectoryEntryRequest {
                directory: directory.to_string(),
                name: name.to_string(),
            })
            .await
        {
            Ok(response) => response.into_inner().entry.ok_or(ChunkStepError::NotFound),
            Err(status) if status.code() == tonic::Code::NotFound => Err(ChunkStepError::NotFound),
            Err(status) if status.message().contains("no entry is found") => {
                Err(ChunkStepError::NotFound)
            }
            Err(status) => Err(ChunkStepError::Storage(StorageError::Unknown(format!(
                "filer lookup of {path}: {status}"
            )))),
        }
    }

    /// Write `data` at `offset` of the file at `path` as one new chunk,
    /// keeping every byte of the file outside `[offset, offset + len)`.
    pub(crate) async fn write_chunk(
        &self,
        path: &str,
        offset: u64,
        data: &[u8],
    ) -> Result<(), ChunkStepError> {
        let mut client = self.client().await?;
        let mut last_refusal = String::new();
        for _ in 0..ENTRY_CHANGED_ATTEMPTS {
            let entry = self.lookup(&mut client, path).await?;
            refuse_unchunked(&entry, false)?;

            let chunk = self
                .upload_chunk(&mut client, path, offset, data, newest_chunk_ts(&entry))
                .await?;

            let mut updated = entry.clone();
            updated.chunks.push(chunk);
            let attributes = updated.attributes.get_or_insert_with(Default::default);
            attributes.file_size = attributes.file_size.max(offset + data.len() as u64);
            attributes.mtime = unix_seconds();
            attributes.md5 = Vec::new();

            match self
                .update_if_unchanged(&mut client, path, entry, updated)
                .await
            {
                Ok(()) => return Ok(()),
                Err(UpdateRefused::Changed(reason)) => last_refusal = reason,
                Err(UpdateRefused::Failed(e)) => return Err(e.into()),
            }
        }
        Err(ChunkStepError::Storage(StorageError::Unknown(format!(
            "write at {offset} of {path}: the entry kept changing under the write: {last_refusal}"
        ))))
    }

    /// Cut the file at `path` to `size` bytes, `0 < size`, by its chunks:
    /// chunks starting at or past `size` are dropped and a chunk across it
    /// is clipped. A size at or past the file's length is not a cut and is
    /// refused to the caller, which extends files on the HTTP path.
    pub(crate) async fn clip(&self, path: &str, size: u64) -> Result<(), ChunkStepError> {
        let mut client = self.client().await?;
        let mut last_refusal = String::new();
        for _ in 0..ENTRY_CHANGED_ATTEMPTS {
            let entry = self.lookup(&mut client, path).await?;
            refuse_unchunked(&entry, true)?;
            let length = entry_length(&entry);
            if size >= length {
                return Err(ChunkStepError::Storage(StorageError::Unknown(format!(
                    "clip of {path} to {size} bytes: the file holds {length}"
                ))));
            }

            let mut updated = entry.clone();
            updated.chunks = entry
                .chunks
                .iter()
                .filter(|c| (c.offset as u64) < size)
                .cloned()
                .map(|mut c| {
                    let end = c.offset as u64 + c.size;
                    if end > size {
                        c.size = size - c.offset as u64;
                    }
                    c
                })
                .collect();
            let attributes = updated.attributes.get_or_insert_with(Default::default);
            attributes.file_size = size;
            attributes.mtime = unix_seconds();
            attributes.md5 = Vec::new();

            match self
                .update_if_unchanged(&mut client, path, entry, updated)
                .await
            {
                Ok(()) => return Ok(()),
                Err(UpdateRefused::Changed(reason)) => last_refusal = reason,
                Err(UpdateRefused::Failed(e)) => return Err(e.into()),
            }
        }
        Err(ChunkStepError::Storage(StorageError::Unknown(format!(
            "truncate of {path} to {size}: the entry kept changing under it: {last_refusal}"
        ))))
    }

    /// Keep `mode` as the mode of the file at `path`: the entry's
    /// permission bits become `mode`, its type bits, chunks and every other
    /// attribute stay as they were, and its content is not read (ADR-036
    /// Update `file-modes-2026-12-22`, M5).
    pub(crate) async fn set_mode(&self, path: &str, mode: u32) -> Result<(), ChunkStepError> {
        let mut client = self.client().await?;
        let mut last_refusal = String::new();
        for _ in 0..ENTRY_CHANGED_ATTEMPTS {
            let entry = self.lookup(&mut client, path).await?;
            let updated = with_mode(&entry, mode)?;
            match self
                .update_if_unchanged(&mut client, path, entry, updated)
                .await
            {
                Ok(()) => return Ok(()),
                Err(UpdateRefused::Changed(reason)) => last_refusal = reason,
                Err(UpdateRefused::Failed(e)) => return Err(e.into()),
            }
        }
        Err(ChunkStepError::Storage(StorageError::Unknown(format!(
            "mode {mode:o} of {path}: the entry kept changing under it: {last_refusal}"
        ))))
    }

    /// Store `data`, the bytes at `offset` of the file at `path`, as one
    /// chunk no entry holds yet (the write-back queue's upload).
    pub(crate) async fn upload(
        &self,
        path: &str,
        offset: u64,
        data: &[u8],
    ) -> Result<FileChunk, StorageError> {
        let mut client = self.client().await?;
        self.upload_chunk(&mut client, path, offset, data, 0)
            .await
            .map_err(|e| match e {
                ChunkStepError::Storage(s) => s,
                other => StorageError::Unknown(format!("upload of {path}: {other:?}")),
            })
    }

    /// Write `entry`, a file whose chunks are all stored, at `path`.
    pub(crate) async fn create(&self, path: &str, entry: Entry) -> Result<(), StorageError> {
        let mut client = self.client().await?;
        let (directory, _) =
            split_path(path).map_err(|_| StorageError::InvalidPath(path.to_string()))?;
        let answer = client
            .create_entry(CreateEntryRequest {
                directory: directory.to_string(),
                entry: Some(entry),
                fsync: true,
                ..Default::default()
            })
            .await
            .map_err(|s| StorageError::Unknown(format!("filer create of {path}: {s}")))?
            .into_inner();
        if answer.error.is_empty() {
            return Ok(());
        }
        Err(StorageError::Unknown(format!(
            "filer create of {path}: {}",
            answer.error
        )))
    }

    /// Send `requests` on one `StreamMutateEntry` stream and answer each
    /// one's final response, in the order sent.
    pub(crate) async fn stream_mutate(
        &self,
        requests: Vec<filer_pb::StreamMutateEntryRequest>,
        timeout: Duration,
    ) -> Result<Vec<filer_pb::StreamMutateEntryResponse>, StorageError> {
        let mut client = self.client().await?;
        let sent = requests.len();
        let mut request = tonic::Request::new(futures::stream::iter(requests));
        request.set_timeout(timeout);
        let mut responses = client
            .stream_mutate_entry(request)
            .await
            .map_err(|s| StorageError::Unavailable(format!("filer mutate stream: {s}")))?
            .into_inner();
        let mut answers: std::collections::HashMap<u64, filer_pb::StreamMutateEntryResponse> =
            std::collections::HashMap::with_capacity(sent);
        while answers.len() < sent {
            match responses.message().await {
                Ok(Some(response)) if response.is_last => {
                    answers.insert(response.request_id, response);
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(s) => {
                    return Err(StorageError::Unavailable(format!(
                        "filer mutate stream: {s}"
                    )))
                }
            }
        }
        (0..sent as u64)
            .map(|id| {
                answers.remove(&id).ok_or_else(|| {
                    StorageError::Unavailable(format!(
                        "filer mutate stream ended before change {id} of {sent} was answered"
                    ))
                })
            })
            .collect()
    }

    /// One chunk of `data` on a volume server the filer assigns for `path`.
    async fn upload_chunk(
        &self,
        client: &mut SeaweedFilerClient<Channel>,
        path: &str,
        offset: u64,
        data: &[u8],
        newest_existing_ts: i64,
    ) -> Result<FileChunk, ChunkStepError> {
        let assigned = client
            .assign_volume(AssignVolumeRequest {
                count: 1,
                path: path.to_string(),
                expected_data_size: data.len() as u64,
                ..Default::default()
            })
            .await
            .map_err(|s| StorageError::Unknown(format!("filer assign for {path}: {s}")))?
            .into_inner();
        if !assigned.error.is_empty() {
            return Err(StorageError::Unknown(format!(
                "filer assign for {path}: {}",
                assigned.error
            ))
            .into());
        }
        let location = assigned.location.ok_or_else(|| {
            StorageError::Unknown(format!("filer assign for {path} named no volume server"))
        })?;
        let server = if location.public_url.is_empty() {
            location.url
        } else {
            location.public_url
        };

        let name = path.rsplit('/').next().unwrap_or("chunk").to_string();
        let form = reqwest::multipart::Form::new().part(
            "file",
            reqwest::multipart::Part::bytes(data.to_vec())
                .file_name(name)
                .mime_str("application/octet-stream")
                .map_err(|e| StorageError::Unknown(e.to_string()))?,
        );
        let mut request = self
            .http
            .post(format!("http://{server}/{}", assigned.file_id))
            .multipart(form);
        if !assigned.auth.is_empty() {
            request = request.header("Authorization", format!("BEARER {}", assigned.auth));
        }
        let response = request.send().await.map_err(StorageError::from)?;
        let status = response.status();
        let uploaded: VolumeUpload = response.json().await.map_err(|e| {
            StorageError::Unknown(format!("volume upload for {path}: HTTP {status}: {e}"))
        })?;
        if !status.is_success() || !uploaded.error.is_empty() {
            return Err(StorageError::Unknown(format!(
                "volume upload for {path}: HTTP {status}: {}",
                uploaded.error
            ))
            .into());
        }
        if uploaded.size != data.len() as u64 && uploaded.gzip == 0 {
            return Err(StorageError::Unknown(format!(
                "volume upload for {path} stored {} bytes of {}",
                uploaded.size,
                data.len()
            ))
            .into());
        }

        Ok(FileChunk {
            file_id: assigned.file_id.clone(),
            offset: offset as i64,
            size: data.len() as u64,
            modified_ts_ns: unix_nanos().max(newest_existing_ts.saturating_add(1)),
            e_tag: uploaded.e_tag,
            fid: parse_file_id(&assigned.file_id),
            is_compressed: uploaded.gzip > 0,
            ..Default::default()
        })
    }

    /// Replace the entry at `path` with `updated` only if it is still
    /// `expected`.
    async fn update_if_unchanged(
        &self,
        client: &mut SeaweedFilerClient<Channel>,
        path: &str,
        expected: Entry,
        updated: Entry,
    ) -> Result<(), UpdateRefused> {
        let (directory, _) = split_path(path).map_err(|e| match e {
            ChunkStepError::Storage(s) => UpdateRefused::Failed(s),
            _ => UpdateRefused::Failed(StorageError::InvalidPath(path.to_string())),
        })?;
        let result = client
            .update_entry(UpdateEntryRequest {
                directory: directory.to_string(),
                entry: Some(updated),
                condition: Some(WriteCondition {
                    clauses: vec![Clause {
                        kind: Kind::IfEntryEqual as i32,
                        expected_entry: Some(expected),
                        ..Default::default()
                    }],
                }),
                ..Default::default()
            })
            .await;
        match result {
            Ok(_) => Ok(()),
            Err(status)
                if status.code() == tonic::Code::FailedPrecondition
                    || status.code() == tonic::Code::Aborted =>
            {
                Err(UpdateRefused::Changed(status.message().to_string()))
            }
            Err(status) => Err(UpdateRefused::Failed(StorageError::Unknown(format!(
                "filer update of {path}: {status}"
            )))),
        }
    }
}

enum UpdateRefused {
    Changed(String),
    Failed(StorageError),
}

/// A volume server's answer to an upload.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct VolumeUpload {
    size: u64,
    #[serde(rename = "eTag")]
    e_tag: String,
    gzip: u32,
    error: String,
}

/// The entry's length as the filer reads it: the larger of its recorded size
/// and the end of its last chunk.
fn entry_length(entry: &Entry) -> u64 {
    let chunks_end = entry
        .chunks
        .iter()
        .map(|c| c.offset as u64 + c.size)
        .max()
        .unwrap_or(0);
    let recorded = entry.attributes.as_ref().map(|a| a.file_size).unwrap_or(0);
    chunks_end.max(recorded).max(entry.content.len() as u64)
}

fn newest_chunk_ts(entry: &Entry) -> i64 {
    entry
        .chunks
        .iter()
        .map(|c| c.modified_ts_ns)
        .max()
        .unwrap_or(0)
}

/// `entry` with `mode` as its permission bits, its type bits and every
/// other attribute as they were; no setuid, setgid or sticky bit survives.
/// A directory's mode is not set.
fn with_mode(entry: &Entry, mode: u32) -> Result<Entry, ChunkStepError> {
    if entry.is_directory {
        return Err(ChunkStepError::Storage(StorageError::IsDirectory(
            entry.name.clone(),
        )));
    }
    let mut updated = entry.clone();
    let attributes = updated.attributes.get_or_insert_with(Default::default);
    attributes.file_mode = (attributes.file_mode & !0o7777) | (mode & 0o777);
    attributes.ctime = unix_seconds();
    Ok(updated)
}

/// Refuse an entry whose bytes are not plain chunks this module rewrites.
fn refuse_unchunked(entry: &Entry, clipping: bool) -> Result<(), ChunkStepError> {
    if entry.is_directory {
        return Err(ChunkStepError::Storage(StorageError::IsDirectory(
            entry.name.clone(),
        )));
    }
    if !entry.content.is_empty() {
        return Err(ChunkStepError::NotChunked("inline content"));
    }
    if !entry.hard_link_id.is_empty() {
        return Err(ChunkStepError::NotChunked("a hard link"));
    }
    if entry.remote_entry.is_some() {
        return Err(ChunkStepError::NotChunked("a remote entry"));
    }
    if clipping && entry.chunks.iter().any(|c| c.is_chunk_manifest) {
        return Err(ChunkStepError::NotChunked("a chunk manifest"));
    }
    Ok(())
}

fn split_path(path: &str) -> Result<(&str, &str), ChunkStepError> {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rsplit_once('/') {
        Some((dir, name)) if !name.is_empty() => Ok((if dir.is_empty() { "/" } else { dir }, name)),
        _ => Err(ChunkStepError::Storage(StorageError::InvalidPath(
            path.to_string(),
        ))),
    }
}

/// `3,01637037d6` as the filer's `FileId`: the volume, then the key and the
/// last 8 hex digits as the cookie.
fn parse_file_id(file_id: &str) -> Option<FileId> {
    let (volume, rest) = file_id.split_once(',')?;
    let volume_id = volume.parse().ok()?;
    if rest.len() <= 8 {
        return None;
    }
    let (key, cookie) = rest.split_at(rest.len() - 8);
    Some(FileId {
        volume_id,
        file_key: u64::from_str_radix(key, 16).ok()?,
        cookie: u32::from_str_radix(cookie, 16).ok()?,
    })
}

fn unix_nanos() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

fn unix_seconds() -> i64 {
    unix_nanos() / 1_000_000_000
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_id_splits_into_volume_key_and_cookie() {
        let fid = parse_file_id("3,01637037d6").unwrap();
        assert_eq!(fid.volume_id, 3);
        assert_eq!(fid.file_key, 0x01);
        assert_eq!(fid.cookie, 0x637037d6);
    }

    #[test]
    fn the_grpc_endpoint_is_the_http_port_plus_ten_thousand() {
        let chunks =
            FilerChunks::for_filer_url("http://aegis-storage:8888", Client::new()).unwrap();
        assert_eq!(chunks.endpoint, "http://aegis-storage:18888");
    }

    #[test]
    fn a_path_splits_into_its_directory_and_name() {
        assert_eq!(split_path("/v/a/pack").unwrap(), ("/v/a", "pack"));
        assert_eq!(split_path("/pack").unwrap(), ("/", "pack"));
    }

    /// ITEM-1418: a `chmod` sets the entry's permission bits and keeps its
    /// type bits, its chunks and its size; no setuid bit survives it
    /// (ADR-036 Update `file-modes-2026-12-22`, M5).
    #[test]
    fn an_entrys_mode_is_set_and_the_rest_of_it_kept() {
        let entry = Entry {
            name: "run.sh".to_string(),
            chunks: vec![FileChunk {
                file_id: "3,01637037d6".to_string(),
                size: 9,
                ..Default::default()
            }],
            attributes: Some(filer_pb::FuseAttributes {
                file_size: 9,
                file_mode: (1 << 23) | 0o4660,
                ..Default::default()
            }),
            ..Default::default()
        };

        let updated = with_mode(&entry, 0o755).unwrap();
        let attributes = updated.attributes.clone().unwrap();
        assert_eq!(attributes.file_mode, (1 << 23) | 0o755);
        assert_eq!(attributes.file_size, 9);
        assert_eq!(updated.chunks, entry.chunks);
    }

    /// A directory's mode is not set.
    #[test]
    fn a_directorys_mode_is_not_set() {
        let directory = Entry {
            name: "bin".to_string(),
            is_directory: true,
            ..Default::default()
        };
        assert!(matches!(
            with_mode(&directory, 0o644),
            Err(ChunkStepError::Storage(StorageError::IsDirectory(_)))
        ));
    }
}
