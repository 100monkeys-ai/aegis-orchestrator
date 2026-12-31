// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! SeaweedFS Storage Provider Implementation
//!
//! Provides SeaweedFS-backed distributed storage for AEGIS volumes.
//! Implements the StorageProvider trait as an Anti-Corruption Layer.
//!
//! # Architecture
//!
//! SeaweedFS components:
//! - **Master**: Metadata and leader election
//! - **Volume Server**: Data storage with replication
//! - **Filer**: File system metadata + HTTP API (what we use)
//!
//! # API Endpoints
//!
//! - `GET /path?limit=N&lastFileName=X` with `Accept: application/json` - List a directory, paged
//! - `POST /dir/` - Create directory
//! - `DELETE /dir/?path=/path` - Delete directory
//! - `POST /quota?path=/path&bytes=1000000` - Set quota
//! - `GET /` - Health check

use crate::domain::node_config::{FilerGrpcTlsConfig, SeaweedFSConfig};
use crate::domain::storage::{
    check_plain_storage_path, volume_file_mode, DirEntry, FileAttributes, FileHandle, FileType,
    OpenMode, StorageError, StorageProvider, REGULAR_FILE_MODE,
};
use crate::domain::write_back::UploadedChunk;
use crate::infrastructure::secrets_manager::SecretsManager;
use async_trait::async_trait;
use chrono;
use futures::stream::FuturesUnordered;
use futures::StreamExt;
use reqwest::header::AUTHORIZATION;
use reqwest::{multipart, Client, Method, RequestBuilder, Response, StatusCode};
use serde::{Deserialize, Serialize};

use super::filer_access::FilerSigningKeys;
use super::seaweedfs_chunks::{ChunkStepError, FilerChunks};
use super::seaweedfs_metadata_cache::{Cached, MetadataCache};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

/// Hard ceiling for any single response body materialised from SeaweedFS.
/// Per security audit 002 §4.22, raw `.bytes()` reads are unbounded and a
/// hostile / compromised filer could exhaust orchestrator memory. The cap
/// is the smaller of the per-volume request size and 100 MiB. Reads larger
/// than this MUST be issued via ranged `read_at` against the upper layers.
const SEAWEEDFS_MAX_RESPONSE_BYTES: u64 = 100 * 1024 * 1024;

/// Ceiling for an error body the filer answers, read only to name it.
const SEAWEEDFS_MAX_ERROR_BODY_BYTES: u64 = 64 * 1024;

/// How many times a write the filer asks to retry is sent before it fails.
const PUT_RETRY_ATTEMPTS: usize = 5;

/// The most entries, files and directories together, one usage walk lists
/// under a volume before it stops and reports the usage unreadable.
const USAGE_MAX_ENTRIES: usize = 100_000;

/// The deepest directory, counted from the volume's own (depth 0), one usage
/// walk lists before it stops and reports the usage unreadable.
const USAGE_MAX_DEPTH: usize = 64;

/// Entries asked of the filer per page of a listing.
const USAGE_PAGE_LIMIT: usize = 1000;

/// How many directories one usage walk lists side by side. A request takes
/// some 30 ms where the filer's store is far away, and a volume may hold tens
/// of thousands of directories.
const USAGE_LISTINGS_AT_ONCE: usize = 4;

/// How often one page is asked for before a usage walk ends without it, and
/// the wait before the second time; each further wait is four times as long.
const USAGE_PAGE_TRIES: usize = 4;
const USAGE_PAGE_FIRST_WAIT: Duration = Duration::from_millis(100);

/// How often a read is asked of the filer before the step that made it sees
/// an error, and the wait before the second time; each further wait is four
/// times as long. None is asked again once `READ_ASKED_AGAIN_WITHIN` has
/// passed: a mount gives one call 30 seconds, and a filer that was silent for
/// that long is not merely slow for a moment.
const READ_TRIES: usize = 4;
const READ_FIRST_WAIT: Duration = Duration::from_millis(100);
const READ_ASKED_AGAIN_WITHIN: Duration = Duration::from_secs(10);

/// The most entries one directory is listed with. The listing is whole in
/// memory, so a longer directory is refused; it is never listed in part.
///
/// The sum, for names of 255 bytes, the longest a mount takes: an entry is
/// 32 bytes in a vector that may have doubled (64), its name 255 and the
/// allocator's share 16, so 335 bytes. A listing is held twice at most, by
/// its reader and by the metadata cache's copy or the write-back queue's
/// names: 670 bytes an entry, 67 MB for 100,000. Names of 20 bytes make it
/// 20 MB.
const LISTING_MAX_ENTRIES: usize = 100_000;

/// Entries asked of the filer for each page of a directory's listing. The
/// filer sends each entry whole, a small file's content with it (up to
/// about 6 KB of JSON for a file of 4 KB), so a page is about 6 MB; the
/// filer's own page of 100,000 would be 600 MB.
const LISTING_PAGE_LIMIT: usize = 1000;

/// Why a page of a listing could not be read.
struct PageError {
    why: String,
    /// Whether the same request may be answered a moment later.
    may_pass: bool,
}

/// The bounds of one usage walk.
#[derive(Debug, Clone, Copy)]
struct UsageBounds {
    max_entries: usize,
    max_depth: usize,
    page_limit: usize,
}

const USAGE_BOUNDS: UsageBounds = UsageBounds {
    max_entries: USAGE_MAX_ENTRIES,
    max_depth: USAGE_MAX_DEPTH,
    page_limit: USAGE_PAGE_LIMIT,
};

/// Stream the response body chunk-by-chunk, enforcing a running byte cap.
/// Returns `StorageError::Unknown` the moment the running count exceeds
/// `max_bytes` — without buffering further chunks.
async fn read_capped_body(response: Response, max_bytes: u64) -> Result<Vec<u8>, StorageError> {
    let mut buf: Vec<u8> = Vec::new();
    let mut total: u64 = 0;
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| StorageError::Network(format!("body stream error: {e}")))?;
        total = total.saturating_add(chunk.len() as u64);
        if total > max_bytes {
            drop(buf);
            return Err(StorageError::Unknown(format!(
                "SeaweedFS response exceeded {max_bytes}-byte cap"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// SeaweedFS Filer adapter
pub struct SeaweedFSAdapter {
    /// HTTP client for communicating with filer
    client: Client,

    /// Filer base URL (e.g., "http://localhost:8888")
    filer_url: String,

    /// The keys each HTTP call is signed with (`filer_access`). `None`: the
    /// calls carry no token.
    signing: Option<FilerSigningKeys>,

    /// The filer's gRPC, for the writes its HTTP API cannot make: a write at
    /// offset 0 into a longer file and a cut to a length above 0
    /// (`seaweedfs_chunks`). `None` when the filer URL names no port the
    /// gRPC port can be derived from.
    chunks: Option<FilerChunks>,

    /// AegisFSAL's read cache of the filer's metadata
    /// (`seaweedfs_metadata_cache`): live only while `follow_filer_events`
    /// holds the filer's metadata subscription.
    metadata: Arc<FilerMetadataCache>,

    /// Whether the subscription that keeps `metadata` current has been
    /// started (on the first read, inside the runtime).
    following: AtomicBool,
}

type FilerMetadataCache = MetadataCache<FilerEntryMetadata, DirEntry>;

/// Invalidates its paths in the metadata cache when dropped: at the end of
/// a mutating call, whether it succeeded, failed or was cancelled, after the
/// filer answered and before the caller resumes.
struct Changes<'a> {
    cache: &'a FilerMetadataCache,
    paths: Vec<&'a str>,
    trees: Vec<&'a str>,
}

impl Drop for Changes<'_> {
    fn drop(&mut self) {
        for p in &self.trees {
            self.cache.invalidate_tree(p);
        }
        for p in &self.paths {
            self.cache.invalidate(p);
        }
    }
}

impl SeaweedFSAdapter {
    /// Create new SeaweedFS adapter
    ///
    /// # Arguments
    /// * `filer_url` - Base URL of SeaweedFS filer (e.g., "http://localhost:8888")
    ///
    /// # Returns
    /// * `Self` - Configured adapter instance
    pub fn new(filer_url: impl Into<String>) -> Self {
        Self::with_timeout(filer_url, Duration::from_secs(30))
    }

    /// The adapter as `spec.storage.seaweedfs` sets it up.
    ///
    /// # Errors
    ///
    /// `sign_calls` is set and the signing keys cannot be read or used: the
    /// calls never go on unsigned. `grpc_tls` is set and the filer URL names
    /// no gRPC port.
    pub async fn configured(
        filer_url: impl Into<String>,
        config: Option<&SeaweedFSConfig>,
        secrets: &SecretsManager,
    ) -> anyhow::Result<Self> {
        let mut adapter = Self::new(filer_url);
        if config.is_some_and(|c| c.sign_calls) {
            adapter = adapter.with_signing_keys(FilerSigningKeys::load(secrets).await?)?;
        }
        if let Some(tls) = config.and_then(|c| c.grpc_tls.clone()) {
            adapter = adapter.with_grpc_tls(tls)?;
        }
        Ok(adapter)
    }

    /// Speak TLS to the filer's gRPC (`filer_grpc`).
    ///
    /// # Errors
    ///
    /// The filer URL names no port the gRPC port can be derived from.
    pub fn with_grpc_tls(mut self, tls: FilerGrpcTlsConfig) -> Result<Self, StorageError> {
        self.chunks()?;
        self.chunks = self.chunks.take().map(|chunks| chunks.with_tls(tls));
        Ok(self)
    }

    /// Sign each call to the filer with `keys`.
    ///
    /// # Errors
    ///
    /// The filer URL holds a sign-in, which is sent in the same header.
    pub fn with_signing_keys(mut self, keys: FilerSigningKeys) -> Result<Self, StorageError> {
        let signs_in = reqwest::Url::parse(&self.filer_url)
            .is_ok_and(|url| !url.username().is_empty() || url.password().is_some());
        if signs_in {
            return Err(StorageError::Unavailable(
                "the filer URL holds a sign-in, and signed calls need its header".to_string(),
            ));
        }
        self.signing = Some(keys);
        Ok(self)
    }

    /// Create adapter with custom timeout
    pub fn with_timeout(filer_url: impl Into<String>, timeout: Duration) -> Self {
        let client = Client::builder()
            .timeout(timeout)
            .build()
            .expect("Failed to create HTTP client");

        let filer_url = filer_url.into();
        Self {
            chunks: FilerChunks::for_filer_url(&filer_url, client.clone()),
            client,
            filer_url,
            signing: None,
            metadata: Arc::new(FilerMetadataCache::new()),
            following: AtomicBool::new(false),
        }
    }

    /// A cache already live and never subscribed, for tests of the adapter's
    /// use of it.
    #[cfg(test)]
    fn with_live_cache(self) -> Self {
        self.following.store(true, Ordering::SeqCst);
        self.metadata.set_live(true);
        self
    }

    /// Whether AegisFSAL's read cache of the filer's metadata answers: it
    /// does only while the filer's metadata events are followed. Starts
    /// following them if nothing has yet.
    pub fn read_cache_live(&self) -> bool {
        self.follow();
        self.metadata.is_live()
    }

    /// Start following the filer's metadata events, once.
    fn follow(&self) {
        if self.following.swap(true, Ordering::SeqCst) {
            return;
        }
        let Some(grpc) = self.chunks.as_ref().map(|c| c.grpc().clone()) else {
            return;
        };
        let cache = Arc::downgrade(&self.metadata);
        tokio::spawn(super::seaweedfs_metadata_events::follow_filer_events(
            grpc, cache,
        ));
    }

    fn changes<'a>(&'a self, paths: Vec<&'a str>, trees: Vec<&'a str>) -> Changes<'a> {
        Changes {
            cache: &self.metadata,
            paths,
            trees,
        }
    }

    /// The filer URL of `path`, each of its segments percent-encoded (see
    /// [`encode_filer_path`]), so the filer is asked for exactly the names
    /// `path` holds (ITEM-1516): joined as it was, `%2e%2e` reached the URL
    /// parser as a parent folder and `\\` as a separator. A path that is not
    /// plain names is refused before any request, and the URL is parsed back
    /// and refused unless its path still ends in the path built, so no parser
    /// rule moves a request out of `path`.
    fn build_url(&self, path: &str) -> Result<String, StorageError> {
        crate::domain::storage::check_plain_storage_path(path)?;
        let encoded = encode_filer_path(path);
        let url = format!("{}{}", self.filer_url, encoded);
        let parsed = reqwest::Url::parse(&url)
            .map_err(|e| StorageError::InvalidPath(format!("{}: {e}", path.escape_debug())))?;
        if !parsed.path().ends_with(encoded.as_str()) {
            return Err(StorageError::InvalidPath(format!(
                "{} does not stay itself in a filer URL",
                path.escape_debug()
            )));
        }
        Ok(url)
    }

    /// A call of `method` on `path`, signed when the adapter holds keys.
    fn request(&self, method: Method, path: &str) -> Result<RequestBuilder, StorageError> {
        self.request_moving(method, path, None)
    }

    /// [`Self::request`], for a move from `moved_from` when it is one.
    fn request_moving(
        &self,
        method: Method,
        path: &str,
        moved_from: Option<&str>,
    ) -> Result<RequestBuilder, StorageError> {
        let url = self.build_url(path)?;
        let request = self.client.request(method.clone(), url);
        match &self.signing {
            Some(keys) => {
                let token = keys.authorization(&method, path, moved_from, SystemTime::now())?;
                Ok(request.header(AUTHORIZATION, token))
            }
            None => Ok(request),
        }
    }

    /// The sum of the file sizes under `root` by the filer's listing, or the
    /// reason it could not be read. A few directories are listed at a time,
    /// the pages of one in order; the walk stops at the first failure or
    /// bound.
    async fn sum_listed_sizes(&self, root: &str, bounds: UsageBounds) -> Result<u64, String> {
        // Each directory with its depth, and the entry its next page follows.
        let mut pending: VecDeque<(String, usize, Option<String>)> =
            VecDeque::from([(root.to_string(), 0, None)]);
        let mut asked = FuturesUnordered::new();
        let mut entries_seen: usize = 0;
        let mut total: u64 = 0;

        loop {
            while asked.len() < USAGE_LISTINGS_AT_ONCE {
                let Some((dir, depth, after)) = pending.pop_front() else {
                    break;
                };
                asked.push(async move {
                    let page = self
                        .listing_page_with_retries(&dir, after.as_deref(), bounds.page_limit)
                        .await;
                    (dir, depth, after, page)
                });
            }
            let Some((dir, depth, after, page)) = asked.next().await else {
                return Ok(total);
            };
            let page = page?;
            let more = page.should_display_load_more;
            let last = page.last_file_name.clone();
            let entries = page.into_entries();
            let page_was_empty = entries.is_empty();

            for entry in entries {
                entries_seen += 1;
                if entries_seen > bounds.max_entries {
                    return Err(format!(
                        "the listing of {root} holds more than {} entries",
                        bounds.max_entries
                    ));
                }
                if entry.is_directory() {
                    if depth + 1 > bounds.max_depth {
                        return Err(format!(
                            "{} is deeper than {} directories under {root}",
                            entry.full_path, bounds.max_depth
                        ));
                    }
                    pending.push_back((entry.full_path, depth + 1, None));
                } else {
                    total = total.saturating_add(entry.file_size);
                }
            }

            if !more || page_was_empty {
                continue;
            }
            if last.is_empty() || after.as_deref() == Some(last.as_str()) {
                return Err(format!(
                    "the listing of {dir} asked for another page after {last:?} and named no new last entry"
                ));
            }
            pending.push_front((dir, depth, Some(last)));
        }
    }

    /// [`Self::listing_page`], asked for again when it was not answered or
    /// the filer failed: a walk of many directories does not end on one
    /// failure that passes.
    async fn listing_page_with_retries(
        &self,
        dir: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<DirectoryListing, String> {
        let mut wait = USAGE_PAGE_FIRST_WAIT;
        for _ in 1..USAGE_PAGE_TRIES {
            match self.listing_page(dir, after, limit).await {
                Err(error) if error.may_pass => {
                    tracing::debug!(dir, cause = %error.why, "a page of a listing is asked for again");
                }
                answer => return answer.map_err(|error| error.why),
            }
            tokio::time::sleep(wait).await;
            wait *= 4;
        }
        let last = self.listing_page(dir, after, limit).await;
        last.map_err(|error| error.why)
    }

    /// One page of the filer's listing of `dir`, the page after `after` when
    /// given, or the reason it could not be read.
    async fn listing_page(
        &self,
        dir: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<DirectoryListing, PageError> {
        let passing = |why: String| PageError {
            why,
            may_pass: true,
        };
        let lasting = |why: String| PageError {
            why,
            may_pass: false,
        };
        let mut query: Vec<(&str, String)> = vec![("limit", limit.to_string())];
        if let Some(after) = after {
            query.push(("lastFileName", after.to_string()));
        }

        let response = self
            .request(Method::GET, dir)
            .map_err(|e| lasting(e.to_string()))?
            .header("Accept", "application/json")
            .query(&query)
            .send()
            .await
            .map_err(|e| passing(format!("the listing of {dir} was not answered: {e}")))?;

        let status = response.status();
        if status != StatusCode::OK {
            let body = read_capped_body(response, SEAWEEDFS_MAX_ERROR_BODY_BYTES)
                .await
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_default();
            return Err(PageError {
                why: format!("the listing of {dir} answered HTTP {status}: {body}"),
                may_pass: status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS,
            });
        }

        let body = read_capped_body(response, SEAWEEDFS_MAX_RESPONSE_BYTES)
            .await
            .map_err(|e| passing(format!("the listing of {dir} could not be read: {e}")))?;
        serde_json::from_slice(&body)
            .map_err(|e| lasting(format!("the listing of {dir} could not be decoded: {e}")))
    }

    /// What `keep` makes of every entry of the directory at `path`, read page
    /// after page while the filer says that there is more. An error when a
    /// page cannot be read, or when the directory holds more than
    /// `max_entries`, never a part that looks whole (ITEM-481).
    async fn whole_listing<T>(
        &self,
        path: &str,
        max_entries: usize,
        keep: fn(DirectoryEntry) -> Option<T>,
    ) -> Result<Vec<T>, StorageError> {
        let mut kept = Vec::new();
        let mut seen: usize = 0;
        let mut after: Option<String> = None;
        loop {
            let mut query = vec![("limit", LISTING_PAGE_LIMIT.to_string())];
            if let Some(after) = &after {
                query.push(("lastFileName", after.clone()));
            }
            let (status, body) = self
                .read_answer(path, SEAWEEDFS_MAX_RESPONSE_BYTES, || {
                    Ok(self
                        .request(Method::GET, path)?
                        .header("Accept", "application/json")
                        .query(&query))
                })
                .await?;
            match status {
                StatusCode::OK => {}
                StatusCode::NOT_FOUND => return Err(StorageError::NotFound(path.to_string())),
                status => {
                    return Err(StorageError::Unknown(format!(
                        "Failed to list {path}: HTTP {status}"
                    )))
                }
            }
            let mut page: DirectoryListing = serde_json::from_slice(&body)?;
            drop(body);
            let more = page.should_display_load_more;
            let last = std::mem::take(&mut page.last_file_name);
            let entries = page.into_entries();
            let page_was_empty = entries.is_empty();
            seen += entries.len();
            if seen > max_entries {
                return Err(StorageError::TooManyEntries(max_entries));
            }
            kept.extend(entries.into_iter().filter_map(keep));

            if !more {
                return Ok(kept);
            }
            if page_was_empty || last.is_empty() || after.as_ref() == Some(&last) {
                return Err(StorageError::Unknown(format!(
                    "the listing of {path} asked for another page after {last:?} and named no new last entry"
                )));
            }
            after = Some(last);
        }
    }

    /// The whole content of the file at `path`, for a write that splices
    /// into it or a truncate that cuts or extends it. A file the filer does
    /// not have reads as empty, as a write creates it; any other failure is
    /// an error, never an empty file, so a failed read cannot replace a
    /// file's content with only the bytes being written.
    async fn existing_content(&self, path: &str) -> Result<Vec<u8>, StorageError> {
        let response = self.request(Method::GET, path)?.send().await?;
        match response.status() {
            StatusCode::NOT_FOUND => Ok(Vec::new()),
            status if status.is_success() => {
                read_capped_body(response, SEAWEEDFS_MAX_RESPONSE_BYTES).await
            }
            status => Err(StorageError::Unknown(format!(
                "Failed to read file {path} before writing it: HTTP {status}"
            ))),
        }
    }

    /// The filer's gRPC chunk writer, or why there is none.
    fn chunks(&self) -> Result<&FilerChunks, StorageError> {
        self.chunks.as_ref().ok_or_else(|| {
            StorageError::Unavailable(format!(
                "the filer URL {} names no port its gRPC port can be derived from",
                self.filer_url
            ))
        })
    }

    /// `PUT` of `body` at `path`: at an offset (the filer's offset write,
    /// laying the bytes over the file there, the entry keeping its own
    /// attributes), or as the whole file, which replaces the entry and so
    /// carries the mode the file keeps (ADR-036 Update
    /// `file-modes-2026-12-22`, M2). The filer refuses an offset write that
    /// raced another change to the entry and asks for it again; it is sent
    /// again, with the same bytes at the same offset.
    async fn put_at(&self, path: &str, at: PutAt, body: Vec<u8>) -> Result<(), StorageError> {
        self.put_bytes(path, at, body.into()).await
    }

    /// [`Self::put_at`] of shared bytes.
    async fn put_bytes(
        &self,
        path: &str,
        at: PutAt,
        body: bytes::Bytes,
    ) -> Result<(), StorageError> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            let request = self.request(Method::PUT, path)?.body(body.clone());
            let request = match at {
                PutAt::Offset(offset) => request.query(&[("offset", offset.to_string())]),
                PutAt::Whole { mode } => request.query(&[("mode", format!("{mode:o}"))]),
            };
            let response = request.send().await?;
            let status = response.status();
            if status.is_success() {
                return Ok(());
            }
            let answer = read_capped_body(response, SEAWEEDFS_MAX_ERROR_BODY_BYTES)
                .await
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_default();
            if answer.contains("retry the request") && attempt < PUT_RETRY_ATTEMPTS {
                tokio::time::sleep(Duration::from_millis(20 * attempt as u64)).await;
                continue;
            }
            let place = match at {
                PutAt::Offset(offset) => format!(" at {offset}"),
                PutAt::Whole { .. } => String::new(),
            };
            return Err(StorageError::Unknown(format!(
                "Failed to write file {path}{place}: HTTP {status}: {answer}"
            )));
        }
    }

    /// The first `size` bytes of the file at `path`.
    async fn read_prefix(&self, path: &str, size: u64) -> Result<Vec<u8>, StorageError> {
        if size > SEAWEEDFS_MAX_RESPONSE_BYTES {
            return Err(StorageError::Unknown(format!(
                "Failed to truncate file {path}: {size} bytes exceeds the {SEAWEEDFS_MAX_RESPONSE_BYTES}-byte cap"
            )));
        }
        let response = self
            .request(Method::GET, path)?
            .header("Range", format!("bytes=0-{}", size - 1))
            .send()
            .await?;
        match response.status() {
            status if status.is_success() => {
                let mut kept = read_capped_body(response, SEAWEEDFS_MAX_RESPONSE_BYTES).await?;
                kept.truncate(size as usize);
                Ok(kept)
            }
            StatusCode::NOT_FOUND => Err(StorageError::FileNotFound(path.to_string())),
            status => Err(StorageError::Unknown(format!(
                "Failed to read file {path} before truncating it: HTTP {status}"
            ))),
        }
    }

    /// The filer's own entry for `path`: `GET <path>?metadata=true`, which
    /// SeaweedFS answers with the entry as JSON for a file and a directory
    /// alike (`weed/server/filer_server_handlers_read.go`,
    /// `GetOrHeadHandler`). The filer's root has no entry of its own and is
    /// a directory.
    async fn entry_metadata(&self, path: &str) -> Result<FilerEntryMetadata, StorageError> {
        if path.trim_matches('/').is_empty() {
            return self.filer_entry_metadata(path).await;
        }
        self.follow();
        match self.metadata.entry(path) {
            Some(Cached::Present(entry)) => return Ok(entry),
            Some(Cached::Absent) => return Err(StorageError::FileNotFound(path.to_string())),
            None => {}
        }
        let ticket = self.metadata.ticket();
        let answer = self.filer_entry_metadata(path).await;
        match &answer {
            Ok(entry) => self
                .metadata
                .put_entry(path, Cached::Present(entry.clone()), ticket),
            Err(StorageError::FileNotFound(_)) => {
                self.metadata.put_entry(path, Cached::Absent, ticket)
            }
            Err(_) => {}
        }
        answer
    }

    /// The filer's answer to the read `ask` builds: its status, and its body
    /// when it succeeded, of at most `most` bytes. A read changes nothing, so
    /// one whose answer was lost, or that the filer could not serve at that
    /// moment, is asked again (ITEM-566), each time as a call of its own with
    /// its own token. The last answer is given as it is.
    async fn read_answer(
        &self,
        path: &str,
        most: u64,
        ask: impl Fn() -> Result<RequestBuilder, StorageError>,
    ) -> Result<(StatusCode, Vec<u8>), StorageError> {
        let started = std::time::Instant::now();
        let mut wait = READ_FIRST_WAIT;
        let mut tries = 1;
        loop {
            let (answer, may_pass) = match ask()?.send().await {
                Err(e) => (Err(StorageError::from(e)), true),
                Ok(response) if response.status().is_success() => {
                    let status = response.status();
                    match read_capped_body(response, most).await {
                        Ok(body) => (Ok((status, body)), false),
                        Err(e) => {
                            let lost = matches!(e, StorageError::Network(_));
                            (Err(e), lost)
                        }
                    }
                }
                Ok(response) => {
                    let status = response.status();
                    let may_pass =
                        status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS;
                    (Ok((status, Vec::new())), may_pass)
                }
            };
            if !may_pass || tries == READ_TRIES || started.elapsed() >= READ_ASKED_AGAIN_WITHIN {
                return answer;
            }
            let cause = match &answer {
                Ok((status, _)) => format!("HTTP {status}"),
                Err(e) => e.to_string(),
            };
            tracing::warn!(path, tries, %cause, "the filer did not serve a read; it is asked again");
            tokio::time::sleep(wait).await;
            wait *= 4;
            tries += 1;
        }
    }

    /// The filer's own entry for `path`, asked of the filer, never of the
    /// cache: what a write decides on (`write_at` at 0, `truncate`).
    async fn filer_entry_metadata(&self, path: &str) -> Result<FilerEntryMetadata, StorageError> {
        if path.trim_matches('/').is_empty() {
            return Ok(FilerEntryMetadata {
                mode: GO_MODE_DIR,
                mtime: None,
                file_size: 0,
            });
        }

        let (status, body) = self
            .read_answer(path, SEAWEEDFS_MAX_RESPONSE_BYTES, || {
                Ok(self
                    .request(Method::GET, path)?
                    .header("Accept", "application/json")
                    .query(&[("metadata", "true")]))
            })
            .await?;

        match status {
            StatusCode::OK => serde_json::from_slice(&body)
                .map_err(|e| StorageError::Serialization(format!("metadata of {path}: {e}"))),
            StatusCode::NOT_FOUND => Err(StorageError::FileNotFound(path.to_string())),
            status => Err(StorageError::Unknown(format!(
                "Failed to stat {path}: HTTP {status}"
            ))),
        }
    }
}

#[async_trait]
impl crate::domain::write_back::FilerBatchPort for SeaweedFSAdapter {
    async fn upload(
        &self,
        path: &str,
        offset: u64,
        data: Vec<u8>,
        _deadline: std::time::Instant,
    ) -> Result<crate::domain::write_back::UploadedChunk, StorageError> {
        let chunk = self.chunks()?.upload(path, offset, &data).await?;
        Ok(super::seaweedfs_write_back::uploaded(chunk))
    }

    async fn apply(
        &self,
        epoch: crate::domain::volume_lease::LeaseEpoch,
        batch: Vec<crate::domain::write_back::Mutation>,
        deadline: std::time::Instant,
    ) -> Result<Vec<crate::domain::write_back::Applied>, StorageError> {
        let requests = batch
            .iter()
            .enumerate()
            .map(|(id, m)| super::seaweedfs_write_back::request(id as u64, epoch, m))
            .collect::<Result<Vec<_>, _>>()?;
        let _changes = self.changes(batch.iter().map(|m| m.path()).collect(), vec![]);
        let timeout = deadline.saturating_duration_since(std::time::Instant::now());
        let responses = self.chunks()?.stream_mutate(requests, timeout).await?;
        Ok(responses
            .iter()
            .map(super::seaweedfs_write_back::applied)
            .collect())
    }
}

#[async_trait]
impl StorageProvider for SeaweedFSAdapter {
    async fn create_directory(&self, path: &str) -> Result<(), StorageError> {
        // Validate path
        if !path.starts_with('/') {
            return Err(StorageError::InvalidPath(
                "Path must start with /".to_string(),
            ));
        }

        // A directory the read cache holds as one is there: nothing is made
        // and nothing changes. A file's parent is made before every file is
        // written, so this is asked of the filer once per directory, not
        // once per file. Without the filer's events the mkdir alone is sent,
        // as no answer of the cache is trusted then.
        self.follow();
        if self.metadata.is_live() && !path.trim_matches('/').is_empty() {
            if let Ok(entry) = self.entry_metadata(path.trim_end_matches('/')).await {
                if entry.is_directory() {
                    return Ok(());
                }
            }
        }

        let _changes = self.changes(vec![path], vec![]);

        // The filer's own mkdir: `POST <path>/` with no body
        // (`weed/server/filer_server_handlers_write.go`, `PostHandler`, a
        // path ending in `/` with no content). It makes every missing
        // ancestor, answers 201 for a directory it made and 409 for a path
        // it already holds. A multipart POST to `/dir/` is an upload into the
        // filer's own `/dir`, which makes nothing at `path`; and no file is
        // written into the directory, which a mount would show to the agent.
        let dir = path.trim_end_matches('/');
        if dir.is_empty() {
            return Ok(());
        }

        let response = self
            .request(Method::POST, &format!("{dir}/"))?
            .send()
            .await?;

        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        if status == StatusCode::CONFLICT {
            tracing::debug!("Directory {} already exists, skipping", dir);
            return Ok(());
        }

        let body = read_capped_body(response, SEAWEEDFS_MAX_ERROR_BODY_BYTES)
            .await
            .map(|b| String::from_utf8_lossy(&b).trim().to_string())
            .unwrap_or_default();
        Err(StorageError::Unknown(format!(
            "Failed to create directory {dir}: HTTP {status}: {body}"
        )))
    }

    async fn delete_directory(&self, path: &str) -> Result<(), StorageError> {
        self.filer_delete_directory(path, true).await
    }

    async fn delete_empty_directory(&self, path: &str) -> Result<(), StorageError> {
        self.filer_delete_directory(path, false).await
    }

    async fn set_quota(&self, path: &str, bytes: u64) -> Result<(), StorageError> {
        let _changes = self.changes(vec![path], vec![]);
        // Validate path
        if !path.starts_with('/') {
            return Err(StorageError::InvalidPath(
                "Path must start with /".to_string(),
            ));
        }

        let form = multipart::Form::new()
            .text("path", path.to_string())
            .text("bytes", bytes.to_string());

        let response = self
            .request(Method::POST, "/quota")?
            .multipart(form)
            .send()
            .await?;

        match response.status() {
            StatusCode::OK | StatusCode::CREATED => Ok(()),
            StatusCode::NOT_FOUND => Err(StorageError::NotFound(path.to_string())),
            status => {
                let error_msg = response
                    .text()
                    .await
                    .unwrap_or_else(|_| format!("HTTP {status}"));
                Err(StorageError::Unknown(format!(
                    "Failed to set quota for {path}: {error_msg}"
                )))
            }
        }
    }

    /// The sum of the `FileSize` of every file under `path`, as the filer
    /// lists them: each directory listed page by page and walked in turn,
    /// within the walk's bounds (100,000 entries, a depth of 64). A listing
    /// that fails, a page that cannot be read, a missing directory or a
    /// bound reached answers [`StorageError::UsageUnreadable`], never a
    /// smaller number.
    async fn get_usage(&self, path: &str) -> Result<u64, StorageError> {
        // Validate path
        if !path.starts_with('/') {
            return Err(StorageError::InvalidPath(
                "Path must start with /".to_string(),
            ));
        }

        self.sum_listed_sizes(path, USAGE_BOUNDS)
            .await
            .map_err(|cause| {
                tracing::warn!(path, cause = %cause, "volume usage could not be read from the filer's listing");
                StorageError::UsageUnreadable(cause)
            })
    }

    async fn health_check(&self) -> Result<(), StorageError> {
        // A filer that asks for a token asks for none on its health path.
        let url = self.build_url(match self.signing {
            Some(_) => "/healthz",
            None => "/",
        })?;

        let response = self
            .client
            .get(&url)
            .timeout(Duration::from_secs(5))
            .send()
            .await?;

        if response.status().is_success() {
            Ok(())
        } else {
            Err(StorageError::Unavailable(format!(
                "Filer returned status {}",
                response.status()
            )))
        }
    }

    async fn list_directories(&self, path: &str) -> Result<Vec<String>, StorageError> {
        // Validate path
        if !path.starts_with('/') {
            return Err(StorageError::InvalidPath(
                "Path must start with /".to_string(),
            ));
        }

        self.whole_listing(path, LISTING_MAX_ENTRIES, |e| {
            e.is_directory().then_some(e.full_path)
        })
        .await
    }

    // --- POSIX File Operations (ADR-036) ---

    async fn open_file(&self, path: &str, mode: OpenMode) -> Result<FileHandle, StorageError> {
        // For SeaweedFS HTTP API, we don't need to actually "open" files
        // The FileHandle just stores the path for subsequent operations

        if matches!(mode, OpenMode::ReadOnly) {
            // A read opens a file that exists and is not a directory. The
            // kind is read from the filer's own entry metadata, never from a
            // HEAD: the filer answers a HEAD of a directory 200, and a GET of
            // one with its HTML listing, which a read would return as the
            // file's content.
            match self.entry_metadata(path).await {
                Ok(entry) if entry.is_directory() => {
                    return Err(StorageError::IsDirectory(path.to_string()));
                }
                Ok(_) => {}
                // Any other answer of the filer is not found, as the HEAD's
                // non-success answer was.
                Err(StorageError::Unknown(_)) => {
                    return Err(StorageError::FileNotFound(path.to_string()));
                }
                Err(e) => return Err(e),
            }
        }

        // Create file handle encoding path
        let handle_data = path.as_bytes().to_vec();
        Ok(FileHandle(handle_data))
    }

    async fn read_at(
        &self,
        handle: &FileHandle,
        offset: u64,
        length: usize,
    ) -> Result<Vec<u8>, StorageError> {
        // Decode path from handle
        let path = String::from_utf8(handle.0.clone())
            .map_err(|_| StorageError::InvalidPath("Invalid file handle".to_string()))?;

        // A read of no bytes reads nothing: its range would have no last
        // byte, so the filer is not asked.
        if length == 0 {
            return Ok(Vec::new());
        }

        // Use HTTP Range header for partial reads
        let range_header = format!("bytes={}-{}", offset, offset + length as u64 - 1);

        // 4.22: cap the read at min(requested length + slack, hard cap).
        // The caller-requested `length` is the natural limit; we
        // additionally clamp at `SEAWEEDFS_MAX_RESPONSE_BYTES` so a
        // compromised filer cannot exceed it even if it ignores the
        // Range header.
        let cap = std::cmp::min(length as u64, SEAWEEDFS_MAX_RESPONSE_BYTES);
        let (status, body) = self
            .read_answer(&path, cap, || {
                Ok(self
                    .request(Method::GET, &path)?
                    .header("Range", &range_header))
            })
            .await?;

        match status {
            StatusCode::OK | StatusCode::PARTIAL_CONTENT => Ok(body),
            StatusCode::NOT_FOUND => Err(StorageError::FileNotFound(path)),
            // The range starts at or past the file's end, an empty file's
            // included (RFC 9110 15.5.17): there is nothing to read there,
            // as the local provider reads it.
            StatusCode::RANGE_NOT_SATISFIABLE => Ok(Vec::new()),
            status => Err(StorageError::Unknown(format!(
                "Failed to read file {path}: HTTP {status}"
            ))),
        }
    }

    async fn write_at(
        &self,
        handle: &FileHandle,
        offset: u64,
        data: &[u8],
    ) -> Result<usize, StorageError> {
        // Decode path from handle
        let path = String::from_utf8(handle.0.clone())
            .map_err(|_| StorageError::InvalidPath("Invalid file handle".to_string()))?;

        if data.is_empty() {
            return Ok(0);
        }
        let changed = path.clone();
        let _changes = self.changes(vec![changed.as_str()], vec![]);

        // A write past offset 0 is the filer's own offset write: one chunk
        // of only these bytes, laid over the file at `offset`, holes reading
        // as zeros. Nothing of the file is read or written again.
        if offset > 0 {
            self.put_at(&path, PutAt::Offset(offset), data.to_vec())
                .await?;
            return Ok(data.len());
        }

        // At offset 0 the filer's HTTP API replaces the whole file, which is
        // right only when the write covers all of it. Replacing the entry, it
        // carries the file's mode, or a new file's.
        let (length, mode) = match self.filer_entry_metadata(&path).await {
            Ok(entry) if entry.is_directory() => return Err(StorageError::IsDirectory(path)),
            Ok(entry) => (entry.file_size, volume_file_mode(entry.mode)),
            Err(StorageError::FileNotFound(_)) => (0, REGULAR_FILE_MODE),
            Err(e) => return Err(e),
        };
        let whole = PutAt::Whole { mode };
        if length <= data.len() as u64 {
            self.put_at(&path, whole, data.to_vec()).await?;
            return Ok(data.len());
        }

        // A shorter write at 0 into a longer file (git's `index-pack
        // --fix-thin` rewriting a pack's header) keeps the rest of the file:
        // the bytes go in as one chunk over `[0, len)`.
        match self.chunks()?.write_chunk(&path, 0, data).await {
            Ok(()) => Ok(data.len()),
            Err(ChunkStepError::NotFound) => {
                self.put_at(&path, whole, data.to_vec()).await?;
                Ok(data.len())
            }
            Err(ChunkStepError::NotChunked(held_as)) => {
                // Content held inline in the filer's entry is small by the
                // filer's own limit; it is spliced whole.
                tracing::debug!(%path, held_as, "write at 0 spliced into the whole file");
                let mut content = self.existing_content(&path).await?;
                if content.len() < data.len() {
                    content.resize(data.len(), 0);
                }
                content[..data.len()].copy_from_slice(data);
                self.put_at(&path, whole, content).await?;
                Ok(data.len())
            }
            Err(ChunkStepError::Storage(e)) => Err(e),
        }
    }

    async fn close_file(&self, _handle: &FileHandle) -> Result<(), StorageError> {
        // HTTP-based storage doesn't need explicit close
        Ok(())
    }

    async fn stat(&self, path: &str) -> Result<FileAttributes, StorageError> {
        // The filer's own entry metadata tells a directory from a file (a
        // HEAD cannot: the filer answers a HEAD of a directory 200, serving
        // its listing there), and carries the file's length and time: it is
        // the whole answer, with no HEAD after it.
        let entry = self.entry_metadata(path).await?;
        let mtime = entry.mtime_timestamp();

        if entry.is_directory() {
            return Ok(FileAttributes {
                file_type: FileType::Directory,
                size: 4096,
                mtime,
                atime: mtime,
                ctime: mtime,
                mode: 0o755,
                uid: 1000,
                gid: 1000,
                nlink: 2,
            });
        }

        Ok(FileAttributes {
            file_type: FileType::File,
            size: entry.file_size,
            mtime,
            atime: mtime,
            ctime: mtime,
            mode: volume_file_mode(entry.mode),
            uid: 1000,
            gid: 1000,
            nlink: 1,
        })
    }

    async fn readdir(&self, path: &str) -> Result<Vec<DirEntry>, StorageError> {
        self.follow();
        if let Some(entries) = self.metadata.listing(path) {
            return Ok(entries);
        }
        let ticket = self.metadata.ticket();
        let entries = self.filer_readdir(path).await?;
        self.metadata.put_listing(path, entries.clone(), ticket);
        Ok(entries)
    }

    async fn create_file(&self, path: &str, mode: u32) -> Result<FileHandle, StorageError> {
        let _changes = self.changes(vec![path], vec![]);
        self.filer_create_file(path, volume_file_mode(mode)).await
    }

    /// One `PUT` of the bytes with their mode: the filer makes the missing
    /// parent directories, and its entry once it has every byte.
    async fn write_new_file(
        &self,
        path: &str,
        mode: u32,
        bytes: bytes::Bytes,
    ) -> Result<(), StorageError> {
        let _changes = self.changes(vec![path], vec![]);
        let whole = PutAt::Whole {
            mode: volume_file_mode(mode),
        };
        self.put_bytes(path, whole, bytes).await
    }

    async fn delete_file(&self, path: &str) -> Result<(), StorageError> {
        let _changes = self.changes(vec![path], vec![]);
        self.filer_delete_file(path).await
    }

    async fn rename(&self, from: &str, to: &str) -> Result<(), StorageError> {
        // Either name may be a directory with a tree under it.
        let _changes = self.changes(vec![], vec![from, to]);
        self.filer_rename(from, to).await
    }

    async fn truncate(&self, path: &str, size: u64) -> Result<(), StorageError> {
        let _changes = self.changes(vec![path], vec![]);
        self.filer_truncate(path, size).await
    }

    async fn set_mode(&self, path: &str, mode: u32) -> Result<(), StorageError> {
        // The entry's attributes, set over the filer's gRPC: its HTTP API
        // takes a mode only with the file's whole content.
        let _changes = self.changes(vec![path], vec![]);
        match self.chunks()?.set_mode(path, volume_file_mode(mode)).await {
            Ok(()) => Ok(()),
            Err(ChunkStepError::NotFound) => Err(StorageError::FileNotFound(path.to_string())),
            Err(ChunkStepError::NotChunked(held_as)) => Err(StorageError::Unknown(format!(
                "mode of {path}: the entry is held as {held_as}"
            ))),
            Err(ChunkStepError::Storage(e)) => Err(e),
        }
    }

    fn takes_pieces(&self, _path: &str) -> bool {
        self.chunks.is_some()
    }

    async fn store_piece(
        &self,
        path: &str,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<UploadedChunk, StorageError> {
        check_plain_storage_path(path)?;
        let chunk = self.chunks()?.upload(path, offset, &data).await?;
        Ok(super::seaweedfs_write_back::uploaded(chunk))
    }

    async fn make_of_pieces(
        &self,
        path: &str,
        mode: u32,
        pieces: Vec<UploadedChunk>,
    ) -> Result<(), StorageError> {
        check_plain_storage_path(path)?;
        let _changes = self.changes(vec![path], vec![]);
        let entry = super::seaweedfs_write_back::file_of(path, mode, &pieces)?;
        self.chunks()?.create(path, entry).await
    }
}

impl SeaweedFSAdapter {
    /// The filer's own delete of a directory, `DELETE <path>/`
    /// (`weed/server/filer_server_handlers_write.go`, `DeleteHandler`): with
    /// `recursive=true` it goes with everything under it, with
    /// `recursive=false` the filer refuses one that holds anything. Which is
    /// always said, as a filer may be set to recurse when it is not.
    /// `DELETE /dir/?path=<path>` is a delete of the filer's own `/dir`.
    async fn filer_delete_directory(
        &self,
        path: &str,
        recursive: bool,
    ) -> Result<(), StorageError> {
        let _changes = self.changes(vec![], vec![path]);
        if !path.starts_with('/') {
            return Err(StorageError::InvalidPath(
                "Path must start with /".to_string(),
            ));
        }
        let dir = path.trim_end_matches('/');
        if dir.is_empty() {
            return Err(StorageError::InvalidPath(
                "The filer's root is not deleted".to_string(),
            ));
        }
        let response = self
            .request(Method::DELETE, &format!("{dir}/"))?
            .query(&[("recursive", recursive.to_string())])
            .send()
            .await?;

        match response.status() {
            StatusCode::NO_CONTENT | StatusCode::OK => Ok(()),
            StatusCode::NOT_FOUND => Err(StorageError::NotFound(path.to_string())),
            status => {
                let error_msg = response
                    .text()
                    .await
                    .unwrap_or_else(|_| format!("HTTP {status}"));
                // The filer has no status of its own for a directory that is
                // not empty: its listing says whether that was the reason.
                if !recursive {
                    let held = self.filer_readdir(dir).await;
                    if held.is_ok_and(|entries| !entries.is_empty()) {
                        return Err(StorageError::NotEmpty(path.to_string()));
                    }
                }
                Err(StorageError::Unknown(format!(
                    "Failed to delete directory {path}: {error_msg}"
                )))
            }
        }
    }

    async fn filer_readdir(&self, path: &str) -> Result<Vec<DirEntry>, StorageError> {
        self.whole_listing(path, LISTING_MAX_ENTRIES, |e| {
            Some(DirEntry {
                name: e.name().to_string(),
                file_type: if e.is_directory() {
                    FileType::Directory
                } else {
                    FileType::File
                },
            })
        })
        .await
    }

    async fn filer_create_file(&self, path: &str, mode: u32) -> Result<FileHandle, StorageError> {
        // An empty file, with the mode it keeps: the filer's `PUT` takes it
        // as `mode=` in octal (ADR-036 Update `file-modes-2026-12-22`, M2).
        let response = self
            .request(Method::PUT, path)?
            .query(&[("mode", format!("{mode:o}"))])
            .body(Vec::<u8>::new())
            .send()
            .await?;

        if response.status().is_success() {
            let handle_data = path.as_bytes().to_vec();
            Ok(FileHandle(handle_data))
        } else {
            Err(StorageError::Unknown(format!(
                "Failed to create file {}: HTTP {}",
                path,
                response.status()
            )))
        }
    }

    async fn filer_delete_file(&self, path: &str) -> Result<(), StorageError> {
        let response = self.request(Method::DELETE, path)?.send().await?;

        match response.status() {
            StatusCode::NO_CONTENT | StatusCode::OK => Ok(()),
            StatusCode::NOT_FOUND => Err(StorageError::FileNotFound(path.to_string())),
            status => Err(StorageError::Unknown(format!(
                "Failed to delete file {path}: HTTP {status}"
            ))),
        }
    }

    async fn filer_rename(&self, from: &str, to: &str) -> Result<(), StorageError> {
        // The filer's own move: `POST <to>?mv.from=<from>` with no body
        // (`weed/server/filer_server_handlers_write.go`, `PostHandler` and
        // `move`). It moves a file or a directory with everything under it,
        // replaces an existing file at `to`, and answers 204. A POST without
        // `mv.from` is an upload, which the filer refuses unless it is
        // multipart.
        crate::domain::storage::check_plain_storage_path(from)?;
        let response = self
            .request_moving(Method::POST, to, Some(from))?
            .query(&[("mv.from", from)])
            .send()
            .await?;

        let status = response.status();
        if status.is_success() {
            return Ok(());
        }

        let body = read_capped_body(response, SEAWEEDFS_MAX_ERROR_BODY_BYTES)
            .await
            .map(|b| String::from_utf8_lossy(&b).trim().to_string())
            .unwrap_or_default();

        if status == StatusCode::NOT_FOUND || is_missing_move_source(status, &body) {
            return Err(StorageError::FileNotFound(from.to_string()));
        }

        Err(StorageError::Unknown(format!(
            "Failed to move {from} to {to}: HTTP {status}: {body}"
        )))
    }

    async fn filer_truncate(&self, path: &str, size: u64) -> Result<(), StorageError> {
        let entry = self.filer_entry_metadata(path).await?;
        if entry.is_directory() {
            return Err(StorageError::IsDirectory(path.to_string()));
        }
        let length = entry.file_size;
        if size == length {
            return Ok(());
        }
        let whole = PutAt::Whole {
            mode: volume_file_mode(entry.mode),
        };
        if size == 0 {
            return self.put_at(path, whole, Vec::new()).await;
        }
        if size > length {
            // The filer reads the gap up to a chunk as zeros: one zero byte
            // at the new last offset extends the file.
            let at = match size - 1 {
                0 => whole,
                last => PutAt::Offset(last),
            };
            return self.put_at(path, at, vec![0]).await;
        }

        // A cut to a length above 0: the chunks past it are dropped and the
        // one across it clipped.
        match self.chunks()?.clip(path, size).await {
            Ok(()) => Ok(()),
            Err(ChunkStepError::NotFound) => Err(StorageError::FileNotFound(path.to_string())),
            Err(ChunkStepError::NotChunked(held_as)) => {
                // Content held inline, or a file large enough for a chunk
                // manifest: its first `size` bytes are written back whole.
                tracing::debug!(%path, held_as, size, "truncate wrote the kept bytes back whole");
                let kept = self.read_prefix(path, size).await?;
                self.put_at(path, whole, kept).await
            }
            Err(ChunkStepError::Storage(e)) => Err(e),
        }
    }
}

/// The filer answers a move from a path it does not hold with 400 and
/// `failed to get src entry '…', err: filer: no entry is found in filer
/// store` (`FilerServer.move`; `filer_pb.ErrNotFound`).
fn is_missing_move_source(status: StatusCode, body: &str) -> bool {
    status == StatusCode::BAD_REQUEST
        && body.contains("failed to get src entry")
        && body.contains("no entry is found in filer store")
}

/// Where a `PUT` lays its bytes.
#[derive(Debug, Clone, Copy)]
enum PutAt {
    /// Over the file from this offset; the entry keeps its attributes.
    Offset(u64),
    /// The whole file, replacing the entry, which keeps `mode`.
    Whole { mode: u32 },
}

// ============================================================================
// SeaweedFS API Response Types
// ============================================================================

/// The filer's listing for `GET <dir>` with `Accept: application/json`
/// (`weed/server/filer_server_handlers_read_dir.go`,
/// `listDirectoryHandler`): `{"Version", "Path", "Entries", "Limit",
/// "LastFileName", "ShouldDisplayLoadMore", "EmptyFolder"}`. `Entries` is
/// `null` for an empty directory. Every field has a default, so a listing
/// never fails to decode on an absent key.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct DirectoryListing {
    #[serde(rename = "Path")]
    path: String,

    #[serde(rename = "Entries")]
    entries: Option<Vec<DirectoryEntry>>,

    /// The name of the page's last entry, the `lastFileName` that asks for
    /// the page after it.
    #[serde(rename = "LastFileName")]
    last_file_name: String,

    /// Whether the filer holds entries past this page (the page was full).
    #[serde(rename = "ShouldDisplayLoadMore")]
    should_display_load_more: bool,
}

impl DirectoryListing {
    fn into_entries(self) -> Vec<DirectoryEntry> {
        self.entries.unwrap_or_default()
    }
}

/// One entry of the listing, the filer's `Entry` (`weed/filer/entry.go`):
/// its kind is `Mode`'s `os.ModeDir` bit, as `stat` reads it; the filer
/// sends no `IsDirectory` key.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct DirectoryEntry {
    #[serde(rename = "FullPath")]
    full_path: String,

    #[serde(rename = "Mtime")]
    mtime: Option<String>,

    #[serde(rename = "Mode")]
    mode: u32,

    /// The file's size in bytes; zero for a directory.
    #[serde(rename = "FileSize", default)]
    file_size: u64,
}

impl DirectoryEntry {
    fn is_directory(&self) -> bool {
        self.mode & GO_MODE_DIR != 0
    }

    fn name(&self) -> &str {
        self.full_path.rsplit('/').next().unwrap_or(&self.full_path)
    }
}

/// Go's `os.ModeDir`, the bit the filer's `Mode` carries for a directory
/// (`weed/filer/entry.go`, `Attr.IsDirectory`).
const GO_MODE_DIR: u32 = 1 << 31;

/// The fields `stat` reads from the filer's entry metadata: `Mode` is a Go
/// `os.FileMode`, `Mtime` an RFC 3339 time.
#[derive(Debug, Clone, Deserialize)]
struct FilerEntryMetadata {
    #[serde(rename = "Mode", default)]
    mode: u32,

    #[serde(rename = "Mtime", default)]
    mtime: Option<String>,

    /// The file's length in bytes, as the filer reads it.
    #[serde(rename = "FileSize", default)]
    file_size: u64,
}

impl FilerEntryMetadata {
    fn is_directory(&self) -> bool {
        self.mode & GO_MODE_DIR != 0
    }

    fn mtime_timestamp(&self) -> i64 {
        self.mtime
            .as_deref()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.timestamp())
            .unwrap_or_else(|| chrono::Utc::now().timestamp())
    }
}

/// `path` with every byte but `/` and an RFC 3986 unreserved one (letters,
/// digits, `-`, `.`, `_`, `~`) percent-encoded, so no URL parser reads a
/// segment as other than the name it is (ITEM-1516). The filer decodes the
/// path back to the same names.
fn encode_filer_path(path: &str) -> String {
    let mut encoded = String::with_capacity(path.len());
    for byte in path.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                encoded.push(char::from(byte))
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_adapter_creation() {
        let adapter = SeaweedFSAdapter::new("http://localhost:8888");
        assert_eq!(adapter.filer_url, "http://localhost:8888");
    }

    #[test]
    fn test_url_building() {
        let adapter = SeaweedFSAdapter::new("http://localhost:8888");
        assert_eq!(
            adapter.build_url("/dir/").unwrap(),
            "http://localhost:8888/dir/"
        );
        assert_eq!(
            adapter.build_url("/quota").unwrap(),
            "http://localhost:8888/quota"
        );
        assert_eq!(
            adapter.build_url("/v/100%/a b#c?d").unwrap(),
            "http://localhost:8888/v/100%25/a%20b%23c%3Fd"
        );
    }

    /// `spec.storage.seaweedfs.grpc_tls` reaches the filer's gRPC, and is off
    /// until it is set.
    #[tokio::test]
    async fn the_filers_grpc_speaks_tls_when_the_node_says_so() {
        use crate::infrastructure::event_bus::EventBus;
        use crate::infrastructure::secrets_manager::TestSecretStore;

        let secrets = SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            Arc::new(EventBus::new(16)),
        );
        let mut config = serde_json::json!({ "filer_url": "http://filer:8888" });
        for (tls, uri) in [
            (serde_json::Value::Null, "http://filer:18888"),
            (
                serde_json::json!({ "cert_path": "/c", "key_path": "/k", "ca_cert": "/a" }),
                "https://filer:18888",
            ),
        ] {
            config["grpc_tls"] = tls;
            let config: SeaweedFSConfig = serde_json::from_value(config.clone()).unwrap();
            let adapter =
                SeaweedFSAdapter::configured("http://filer:8888", Some(&config), &secrets)
                    .await
                    .unwrap();
            assert_eq!(adapter.chunks().unwrap().grpc().uri(), uri);
        }
    }

    #[tokio::test]
    async fn test_invalid_path_rejection() {
        let adapter = SeaweedFSAdapter::new("http://localhost:8888");

        // Path must start with /
        let result = adapter.create_directory("invalid/path").await;
        assert!(matches!(result, Err(StorageError::InvalidPath(_))));
    }

    /// The filer's listing of `path` as `listDirectoryHandler` writes it:
    /// each `(name, size)` a file of `size` bytes, a `None` size a
    /// directory (`Mode` carrying `os.ModeDir`).
    fn usage_listing(
        path: &str,
        entries: &[(&str, Option<u64>)],
        last: &str,
        more: bool,
    ) -> String {
        let entries: Vec<serde_json::Value> = entries
            .iter()
            .map(|(name, size)| match size {
                Some(size) => serde_json::json!({
                    "FullPath": format!("{path}/{name}"),
                    "Mtime": "2026-10-15T19:00:00Z",
                    "Mode": 420,
                    "FileSize": size,
                }),
                None => serde_json::json!({
                    "FullPath": format!("{path}/{name}"),
                    "Mtime": "2026-10-15T19:00:00Z",
                    "Mode": 2147484141u32,
                    "FileSize": 0,
                }),
            })
            .collect();
        serde_json::json!({
            "Version": "30GB 3.97",
            "Path": path,
            "Entries": if entries.is_empty() { serde_json::Value::Null } else { serde_json::Value::Array(entries) },
            "Limit": 1000,
            "LastFileName": last,
            "ShouldDisplayLoadMore": more,
            "EmptyFolder": false,
        })
        .to_string()
    }

    /// The filer serves no `/dir/status` route: every probe of it answers
    /// 404, as production's filer does.
    async fn filer_without_dir_status(server: &mut mockito::ServerGuard) {
        server
            .mock("GET", "/dir/status")
            .match_query(mockito::Matcher::Any)
            .with_status(404)
            .create_async()
            .await;
    }

    /// One page of `path`'s listing: the first page (no `lastFileName`)
    /// when `after` is `None`, else the page after `after`.
    async fn filer_listing_page(
        server: &mut mockito::ServerGuard,
        path: &str,
        after: Option<&str>,
        body: String,
    ) -> mockito::Mock {
        let query = match after {
            None => mockito::Matcher::Regex("^limit=[0-9]+$".into()),
            Some(after) => mockito::Matcher::AllOf(vec![
                mockito::Matcher::UrlEncoded("limit".into(), "1000".into()),
                mockito::Matcher::UrlEncoded("lastFileName".into(), after.into()),
            ]),
        };
        server
            .mock("GET", path)
            .match_header("accept", "application/json")
            .match_query(query)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body)
            .expect(1)
            .create_async()
            .await
    }

    /// Regression (volume-usage-reads-zero): usage was asked of a
    /// `/dir/status` route the filer does not serve, and its 404 read as
    /// zero, so every volume read `0 B`. A listing with three files, one of
    /// them in a nested directory, sums their `FileSize`.
    #[tokio::test]
    async fn usage_sums_the_file_sizes_of_a_listing_and_its_nested_directory() {
        let mut server = mockito::Server::new_async().await;
        filer_without_dir_status(&mut server).await;
        let root = filer_listing_page(
            &mut server,
            "/tenant/vol",
            None,
            usage_listing(
                "/tenant/vol",
                &[
                    (".keep", Some(0)),
                    ("DIALOGUE.ogg", Some(2_525_169)),
                    ("generated", None),
                    ("notes.md", Some(1_200)),
                ],
                "notes.md",
                false,
            ),
        )
        .await;
        let nested = filer_listing_page(
            &mut server,
            "/tenant/vol/generated",
            None,
            usage_listing(
                "/tenant/vol/generated",
                &[("image.png", Some(48_000))],
                "image.png",
                false,
            ),
        )
        .await;

        let adapter = SeaweedFSAdapter::new(server.url());
        let result = adapter.get_usage("/tenant/vol").await;

        assert_eq!(
            result,
            Ok(2_525_169 + 1_200 + 48_000),
            "usage must be the sum of the listed files' FileSize, nested directory included"
        );
        root.assert_async().await;
        nested.assert_async().await;
    }

    /// A listing the filer answers in two pages (`ShouldDisplayLoadMore`,
    /// then the page after `LastFileName`) sums both pages.
    #[tokio::test]
    async fn usage_sums_both_pages_of_a_paged_listing() {
        let mut server = mockito::Server::new_async().await;
        filer_without_dir_status(&mut server).await;
        let first = filer_listing_page(
            &mut server,
            "/tenant/vol",
            None,
            usage_listing(
                "/tenant/vol",
                &[("a.bin", Some(1_000)), ("b.bin", Some(2_000))],
                "b.bin",
                true,
            ),
        )
        .await;
        let second = filer_listing_page(
            &mut server,
            "/tenant/vol",
            Some("b.bin"),
            usage_listing("/tenant/vol", &[("c.bin", Some(4_000))], "c.bin", false),
        )
        .await;

        let adapter = SeaweedFSAdapter::new(server.url());
        let result = adapter.get_usage("/tenant/vol").await;

        assert_eq!(
            result,
            Ok(7_000),
            "usage must sum every page of the listing"
        );
        first.assert_async().await;
        second.assert_async().await;
    }

    /// Replaces `test_get_usage_returns_zero_for_not_found`: a filer that
    /// answers the listing with a 500 answers an error, never zero, and the
    /// error's sentence is the one the write path refuses with.
    #[tokio::test]
    async fn usage_of_a_filer_500_is_an_error_not_zero() {
        let mut server = mockito::Server::new_async().await;
        filer_without_dir_status(&mut server).await;
        server
            .mock("GET", "/tenant/vol")
            .match_query(mockito::Matcher::Any)
            .with_status(500)
            .with_body("filer: internal error")
            .create_async()
            .await;

        let adapter = SeaweedFSAdapter::new(server.url());
        let result = adapter.get_usage("/tenant/vol").await;

        let error = result.expect_err("a filer 500 must be an error, not a usage");
        assert_eq!(
            error.to_string(),
            "The volume's usage could not be read; try again."
        );
    }

    /// A new volume's directory holds only its `.keep` sentinel: its usage
    /// is read from the listing and is zero, so its first write is admitted.
    #[tokio::test]
    async fn usage_of_a_directory_holding_only_its_keep_is_zero() {
        let mut server = mockito::Server::new_async().await;
        filer_without_dir_status(&mut server).await;
        let listing = filer_listing_page(
            &mut server,
            "/tenant/vol",
            None,
            usage_listing("/tenant/vol", &[(".keep", Some(0))], ".keep", false),
        )
        .await;

        let adapter = SeaweedFSAdapter::new(server.url());
        let result = adapter.get_usage("/tenant/vol").await;

        assert_eq!(result, Ok(0));
        listing.assert_async().await;
    }

    // Regression tests for DirectoryListing deserialization

    #[test]
    fn test_directory_listing_with_entries_deserializes() {
        // The filer's listing: a directory's kind is `Mode`'s `os.ModeDir`
        let json = r#"{"Version":"2.x","Path":"/foo","Entries":[{"FullPath":"/foo/bar","Mtime":"2026-01-01T00:00:00Z","Mode":2147484141}],"Limit":100}"#;
        let listing: DirectoryListing =
            serde_json::from_str(json).expect("should deserialize canonical filer response");
        assert_eq!(listing.path, "/foo");
        let entries = listing.into_entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].full_path, "/foo/bar");
        assert!(entries[0].is_directory());
    }

    #[test]
    fn test_directory_listing_absent_entries_deserializes_to_empty_vec() {
        // SeaweedFS may omit the Entries field for empty directories
        let json = r#"{"Path": "/foo"}"#;
        let listing: DirectoryListing =
            serde_json::from_str(json).expect("should deserialize when Entries is absent");
        assert_eq!(listing.path, "/foo");
        assert!(listing.into_entries().is_empty());
    }

    // Regression: readdir and list_directories must send Accept: application/json so that
    // SeaweedFS returns JSON instead of an HTML directory listing page.
    // Before this fix, the filer returned HTML, causing JSON deserialization to fail with
    // a Serialization error rather than returning directory entries.

    #[tokio::test]
    async fn test_readdir_sends_accept_json_header() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("GET", "/tenant/vol")
            .match_query(mockito::Matcher::Exact("limit=1000".into()))
            .match_header("accept", "application/json")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"Path":"/tenant/vol","Entries":[]}"#)
            .create_async()
            .await;

        let adapter = SeaweedFSAdapter::new(server.url());
        let result = adapter.readdir("/tenant/vol").await;
        assert!(
            result.is_ok(),
            "readdir must succeed when Accept header is present: {result:?}"
        );
        assert!(result.unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_list_directories_sends_accept_json_header() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("GET", "/tenant/vol")
            .match_query(mockito::Matcher::Exact("limit=1000".into()))
            .match_header("accept", "application/json")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"Path":"/tenant/vol","Entries":[]}"#)
            .create_async()
            .await;

        let adapter = SeaweedFSAdapter::new(server.url());
        let result = adapter.list_directories("/tenant/vol").await;
        assert!(
            result.is_ok(),
            "list_directories must succeed when Accept header is present: {result:?}"
        );
        assert!(result.unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_get_usage_sends_accept_json_header() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("GET", "/tenant/vol")
            .match_header("accept", "application/json")
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(usage_listing(
                "/tenant/vol",
                &[("a.bin", Some(4096))],
                "a.bin",
                false,
            ))
            .create_async()
            .await;

        let adapter = SeaweedFSAdapter::new(server.url());
        let result = adapter.get_usage("/tenant/vol").await;
        assert_eq!(
            result,
            Ok(4096),
            "get_usage must parse the JSON listing when Accept header is present"
        );
    }

    struct SlowFiler {
        url: String,
        /// The most requests it had at a time.
        most: Arc<std::sync::atomic::AtomicUsize>,
        /// The folder of each request.
        asked: Arc<std::sync::Mutex<Vec<String>>>,
    }

    /// A filer that takes a while for each request, holding a volume of 20
    /// folders with a file of 10 bytes in each. It fails the first `failures`
    /// requests for the folder `d07`.
    async fn slow_filer(failures: usize) -> SlowFiler {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (now, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let filer = SlowFiler {
            url,
            most: most.clone(),
            asked: asked.clone(),
        };
        let failures = Arc::new(AtomicUsize::new(failures));
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let (now, most) = (now.clone(), most.clone());
                let (asked, failures) = (asked.clone(), failures.clone());
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        request.push(stream.read_u8().await.unwrap());
                    }
                    most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    now.fetch_sub(1, Ordering::SeqCst);
                    let request = String::from_utf8(request).unwrap();
                    let dir = request.split([' ', '?']).nth(1).unwrap();
                    asked.lock().unwrap().push(dir.to_string());
                    let one_less = |left: usize| left.checked_sub(1);
                    let fails = dir == "/tenant/vol/d07"
                        && failures
                            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, one_less)
                            .is_ok();
                    let status = if fails { "500 Failed" } else { "200 OK" };
                    let body = if dir == "/tenant/vol" {
                        let names: Vec<String> = (0..20).map(|n| format!("d{n:02}")).collect();
                        let folders: Vec<_> = names.iter().map(|n| (n.as_str(), None)).collect();
                        usage_listing(dir, &folders, "d19", false)
                    } else {
                        usage_listing(dir, &[("f", Some(10))], "f", false)
                    };
                    let head = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
                         Connection: close\r\nContent-Length: {}\r\n\r\n",
                        body.len()
                    );
                    stream.write_all(head.as_bytes()).await.unwrap();
                    stream.write_all(body.as_bytes()).await.unwrap();
                });
            }
        });
        filer
    }

    #[tokio::test]
    async fn a_few_folders_of_a_volume_are_listed_side_by_side() {
        let filer = slow_filer(0).await;
        let adapter = SeaweedFSAdapter::new(filer.url);
        assert_eq!(adapter.get_usage("/tenant/vol").await, Ok(200));
        let most = filer.most.load(Ordering::SeqCst);
        assert!((2..=4).contains(&most), "{most} requests at a time");
    }

    #[tokio::test]
    async fn a_page_that_fails_twice_is_asked_for_again_and_no_other() {
        let filer = slow_filer(2).await;
        let adapter = SeaweedFSAdapter::new(filer.url);
        assert_eq!(adapter.get_usage("/tenant/vol").await, Ok(200));
        let asked = filer.asked.lock().unwrap();
        let times = |dir: &str| asked.iter().filter(|asked| *asked == dir).count();
        assert_eq!(times("/tenant/vol/d07"), 3);
        assert_eq!(times("/tenant/vol"), 1);
        assert_eq!(asked.len(), 23, "the volume, its 20 folders and two again");
    }

    /// A folder the filer does not have is not there a moment later either.
    #[tokio::test]
    async fn a_missing_folder_is_asked_for_once() {
        let mut server = mockito::Server::new_async().await;
        let missing = server
            .mock("GET", "/tenant/vol")
            .match_query(mockito::Matcher::Any)
            .with_status(404)
            .expect(1)
            .create_async()
            .await;
        let adapter = SeaweedFSAdapter::new(server.url());
        let usage = adapter.get_usage("/tenant/vol").await;
        assert!(matches!(usage, Err(StorageError::UsageUnreadable(_))));
        missing.assert_async().await;
    }

    /// A walk past its entry bound stops and reports the usage unreadable,
    /// never the smaller sum it had reached.
    #[tokio::test]
    async fn usage_past_the_entry_bound_is_unreadable_not_a_smaller_sum() {
        let mut server = mockito::Server::new_async().await;
        filer_listing_page(
            &mut server,
            "/tenant/vol",
            None,
            usage_listing(
                "/tenant/vol",
                &[("a", Some(1)), ("b", Some(1)), ("c", Some(1))],
                "c",
                false,
            ),
        )
        .await;

        let adapter = SeaweedFSAdapter::new(server.url());
        let bounds = UsageBounds {
            max_entries: 2,
            ..USAGE_BOUNDS
        };
        let result = adapter.sum_listed_sizes("/tenant/vol", bounds).await;

        let cause = result.expect_err("past the entry bound the usage is unreadable");
        assert!(cause.contains("more than 2 entries"), "{cause}");
    }

    /// A walk that meets a directory past its depth bound stops and reports
    /// the usage unreadable.
    #[tokio::test]
    async fn usage_past_the_depth_bound_is_unreadable() {
        let mut server = mockito::Server::new_async().await;
        filer_listing_page(
            &mut server,
            "/tenant/vol",
            None,
            usage_listing("/tenant/vol", &[("one", None)], "one", false),
        )
        .await;
        filer_listing_page(
            &mut server,
            "/tenant/vol/one",
            None,
            usage_listing("/tenant/vol/one", &[("two", None)], "two", false),
        )
        .await;

        let adapter = SeaweedFSAdapter::new(server.url());
        let bounds = UsageBounds {
            max_depth: 1,
            ..USAGE_BOUNDS
        };
        let result = adapter.sum_listed_sizes("/tenant/vol", bounds).await;

        let cause = result.expect_err("past the depth bound the usage is unreadable");
        assert!(cause.contains("deeper than 1 directories"), "{cause}");
    }

    /// The walk's bounds are the ones the usage decision names: 100,000
    /// entries and a depth of 64 per volume.
    #[test]
    fn usage_bounds_are_a_hundred_thousand_entries_and_depth_sixty_four() {
        assert_eq!(USAGE_BOUNDS.max_entries, 100_000);
        assert_eq!(USAGE_BOUNDS.max_depth, 64);
    }

    /// The filer's own answer for a directory: `GET <path>?metadata=true`
    /// returns the entry as JSON, its `Mode` a Go `os.FileMode` carrying
    /// `os.ModeDir` (`1 << 31`); here `ModeDir | 0o755`. A HEAD of the same
    /// path answers 200 with no sign of the kind, as the filer does for a
    /// directory (it serves the directory's listing).
    const DIRECTORY_METADATA: &str = r#"{"FullPath":"/tenant/vol/repo/.git","Mtime":"2026-10-11T14:27:33.5Z","Crtime":"2026-10-11T14:27:33.5Z","Mode":2147484141,"Uid":0,"Gid":0,"Mime":"","FileSize":0,"Extended":null}"#;

    async fn filer_answering(path: &str, metadata: &str) -> mockito::ServerGuard {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", path)
            .match_query(mockito::Matcher::UrlEncoded(
                "metadata".into(),
                "true".into(),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(metadata)
            .create_async()
            .await;
        server
    }

    /// Regression (clone-work-tree-io-error): `stat` answered every existing
    /// path as a regular file, so the FUSE LOOKUP of a clone's `.git`
    /// directory told the kernel it was a file and git's next `mkdir` under
    /// it failed with EIO.
    #[tokio::test]
    async fn stat_reports_a_directory_the_filer_marks_as_one() {
        let server = filer_answering("/tenant/vol/repo/.git", DIRECTORY_METADATA).await;

        let attrs = SeaweedFSAdapter::new(server.url())
            .stat("/tenant/vol/repo/.git")
            .await
            .expect("stat of an existing directory");

        assert_eq!(
            (attrs.file_type, attrs.mode),
            (FileType::Directory, 0o755),
            "a directory the filer's metadata marks with ModeDir was not reported as a directory"
        );
    }

    /// The root of a volume, as the FSAL names it (`<remote_path>/`), is a
    /// directory.
    #[tokio::test]
    async fn stat_reports_a_volumes_root_as_a_directory() {
        let server = filer_answering("/tenant/vol/", DIRECTORY_METADATA).await;

        let attrs = SeaweedFSAdapter::new(server.url())
            .stat("/tenant/vol/")
            .await
            .expect("stat of a volume's root");

        assert_eq!(
            (attrs.file_type, attrs.mode),
            (FileType::Directory, 0o755),
            "the root of a volume was not reported as a directory"
        );
    }

    /// Regression (fs-read-of-volume-root-returns-filer-html-2026-10-14): a
    /// read of a volume's root passed the HEAD existence check, which the
    /// filer answers 200 for a directory, and the read then fetched the
    /// filer's HTML listing as the file's content. Opening a directory for
    /// reading is refused from the filer's entry metadata, and nothing is
    /// fetched as content.
    #[tokio::test]
    async fn open_file_of_a_directory_for_reading_is_refused_and_fetches_no_listing() {
        let mut server = filer_answering("/tenant/vol/", DIRECTORY_METADATA).await;
        let listing = server
            .mock("GET", "/tenant/vol/")
            .match_query(mockito::Matcher::Missing)
            .with_status(200)
            .with_header("content-type", "text/html")
            .with_body("<html>SeaweedFS Filer</html>")
            .expect(0)
            .create_async()
            .await;

        let adapter = SeaweedFSAdapter::new(server.url());
        let opened = adapter.open_file("/tenant/vol/", OpenMode::ReadOnly).await;
        let read = match &opened {
            Ok(handle) => Some(
                adapter
                    .read_at(handle, 0, 1024)
                    .await
                    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned()),
            ),
            Err(_) => None,
        };

        assert!(
            matches!(opened, Err(StorageError::IsDirectory(_))),
            "opening a directory for reading was not refused as a directory: {opened:?}, then read {read:?}"
        );
        listing.assert_async().await;
    }

    /// A file stays a regular file, mode 0644, sized by its entry.
    #[tokio::test]
    async fn stat_reports_a_file_with_its_entrys_size() {
        let file_metadata = r#"{"FullPath":"/tenant/vol/repo/HEAD","Mtime":"2026-10-11T14:27:33Z","Mode":420,"FileSize":23,"chunks":[]}"#;
        let server = filer_answering("/tenant/vol/repo/HEAD", file_metadata).await;

        let attrs = SeaweedFSAdapter::new(server.url())
            .stat("/tenant/vol/repo/HEAD")
            .await
            .expect("stat of an existing file");

        assert_eq!(
            (attrs.file_type, attrs.mode, attrs.size),
            (FileType::File, 0o644, 23),
            "a file was not reported as a regular file with its size"
        );
    }

    /// ITEM-1418: a file the filer stores 0755 is reported 0755, so the
    /// FUSE view lets a step execute it; any other stored mode is reported
    /// as one of git's two (ADR-036 Update `file-modes-2026-12-22`, M3).
    #[tokio::test]
    async fn stat_reports_the_files_stored_mode_as_one_of_gits_two() {
        for (stored, reported) in [
            (0o755, 0o755),
            (0o4755, 0o755),
            (0o660, 0o644),
            (0o644, 0o644),
        ] {
            let metadata = format!(
                r#"{{"FullPath":"/tenant/vol/run.sh","Mode":{stored},"FileSize":9,"chunks":[]}}"#
            );
            let server = filer_answering("/tenant/vol/run.sh", &metadata).await;

            let attrs = SeaweedFSAdapter::new(server.url())
                .stat("/tenant/vol/run.sh")
                .await
                .expect("stat of an existing file");

            assert_eq!(
                (attrs.file_type, attrs.mode),
                (FileType::File, reported),
                "a file stored with mode {stored:o}"
            );
        }
    }

    /// ITEM-1418: a file is created on the filer with the mode it is created
    /// with, `mode=` in octal as the filer's `PUT` takes it (ADR-036 Update
    /// `file-modes-2026-12-22`, M2).
    #[tokio::test]
    async fn create_file_puts_its_mode_on_the_filer() {
        let mut server = mockito::Server::new_async().await;
        let created = server
            .mock("PUT", "/tenant/vol/run.sh")
            .match_query(mockito::Matcher::Exact("mode=755".into()))
            .match_body(mockito::Matcher::Exact(String::new()))
            .with_status(201)
            .expect(1)
            .create_async()
            .await;

        SeaweedFSAdapter::new(server.url())
            .create_file("/tenant/vol/run.sh", 0o100755)
            .await
            .expect("create run.sh");

        created.assert_async().await;
    }

    /// zaru ITEM-1781: a new file goes to the filer as one `PUT` of its bytes
    /// with its mode. The filer makes the parent directories itself, and
    /// nothing is looked up first.
    #[tokio::test]
    async fn a_new_file_is_one_put_of_its_bytes_and_mode() {
        let mut server = mockito::Server::new_async().await;
        let mut others = Vec::new();
        for method in ["GET", "HEAD", "POST"] {
            others.push(
                server
                    .mock(method, mockito::Matcher::Any)
                    .with_status(599)
                    .expect(0)
                    .create_async()
                    .await,
            );
        }
        let written = server
            .mock("PUT", "/tenant/vol/bin/run.sh")
            .match_query(mockito::Matcher::Exact("mode=755".into()))
            .match_body(mockito::Matcher::Exact("echo hi\n".into()))
            .with_status(201)
            .expect(1)
            .create_async()
            .await;

        SeaweedFSAdapter::new(server.url())
            .write_new_file(
                "/tenant/vol/bin/run.sh",
                0o100755,
                bytes::Bytes::from_static(b"echo hi\n"),
            )
            .await
            .expect("write run.sh");

        written.assert_async().await;
        for other in others {
            other.assert_async().await;
        }
    }

    /// A path the filer does not hold is not found.
    #[tokio::test]
    async fn stat_of_a_missing_path_is_not_found() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/tenant/vol/absent")
            .match_query(mockito::Matcher::Any)
            .with_status(404)
            .create_async()
            .await;

        let result = SeaweedFSAdapter::new(server.url())
            .stat("/tenant/vol/absent")
            .await;

        assert!(
            matches!(result, Err(StorageError::FileNotFound(_))),
            "expected FileNotFound, got {result:?}"
        );
    }

    /// Mocks every request method on any path as an error the test must
    /// never see, so a rename that sends anything but the one move fails.
    async fn refuse_every_other_request(server: &mut mockito::ServerGuard) -> Vec<mockito::Mock> {
        let mut mocks = Vec::new();
        for method in ["HEAD", "GET", "PUT", "DELETE"] {
            mocks.push(
                server
                    .mock(method, mockito::Matcher::Any)
                    .with_status(599)
                    .expect(0)
                    .create_async()
                    .await,
            );
        }
        mocks
    }

    /// The filer's move: `POST <to>?mv.from=<from>` with no body, answered
    /// with `status` and `body` (`FilerServer.move` answers 204 for a move it
    /// made).
    async fn filer_moving(
        server: &mut mockito::ServerGuard,
        from: &str,
        to: &str,
        status: usize,
        body: &str,
    ) -> mockito::Mock {
        server
            .mock("POST", to)
            .match_query(mockito::Matcher::UrlEncoded("mv.from".into(), from.into()))
            .match_body(mockito::Matcher::Exact(String::new()))
            .with_status(status)
            .with_header("content-type", "application/json")
            .with_body(body)
            .expect(1)
            .create_async()
            .await
    }

    /// Regression (clone-work-tree-io-error): `rename` copied the source with
    /// a raw-body POST, which the filer refuses (it reads a POST without
    /// `mv.from` as a multipart upload), so git's lockfile rename of
    /// `.git/config.lock` over `.git/config` failed with EIO. A rename is the
    /// filer's own move, one request with no body.
    #[tokio::test]
    async fn rename_is_one_move_by_the_filer_with_no_body() {
        let mut server = mockito::Server::new_async().await;
        let others = refuse_every_other_request(&mut server).await;
        let other_posts = server
            .mock("POST", mockito::Matcher::Any)
            .with_status(599)
            .expect(0)
            .create_async()
            .await;
        let moved = filer_moving(
            &mut server,
            "/tenant/vol/repo/.git/config.lock",
            "/tenant/vol/repo/.git/config",
            204,
            "",
        )
        .await;

        let result = SeaweedFSAdapter::new(server.url())
            .rename(
                "/tenant/vol/repo/.git/config.lock",
                "/tenant/vol/repo/.git/config",
            )
            .await;

        assert_eq!(result, Ok(()), "the filer's move answered 204");
        moved.assert_async().await;
        other_posts.assert_async().await;
        for mock in others {
            mock.assert_async().await;
        }
    }

    /// A move the filer refuses surfaces the filer's status and its body.
    #[tokio::test]
    async fn rename_refused_by_the_filer_names_its_status_and_body() {
        let mut server = mockito::Server::new_async().await;
        let _others = refuse_every_other_request(&mut server).await;
        let filer_error = r#"{"error":"failed to move entry from '/tenant/vol/a' to '/tenant/vol/b', err: store unavailable"}"#;
        let _moved = filer_moving(
            &mut server,
            "/tenant/vol/a",
            "/tenant/vol/b",
            500,
            filer_error,
        )
        .await;

        let result = SeaweedFSAdapter::new(server.url())
            .rename("/tenant/vol/a", "/tenant/vol/b")
            .await;

        match result {
            Err(StorageError::Unknown(message)) => assert!(
                message.contains("500") && message.contains("store unavailable"),
                "the refusal did not name the filer's status and body: {message}"
            ),
            other => panic!("expected the filer's refusal, got {other:?}"),
        }
    }

    /// A missing source is not found. The filer answers a move from a path
    /// it does not hold with 400 and "failed to get src entry …: filer: no
    /// entry is found in filer store" (`FilerServer.move`).
    #[tokio::test]
    async fn rename_of_a_missing_source_is_not_found() {
        let mut server = mockito::Server::new_async().await;
        let moved = filer_moving(
            &mut server,
            "/tenant/vol/absent",
            "/tenant/vol/b",
            400,
            r#"{"error":"failed to get src entry '/tenant/vol/absent', err: filer: no entry is found in filer store"}"#,
        )
        .await;

        let result = SeaweedFSAdapter::new(server.url())
            .rename("/tenant/vol/absent", "/tenant/vol/b")
            .await;

        assert_eq!(
            result,
            Err(StorageError::FileNotFound("/tenant/vol/absent".to_string())),
            "a move from a missing source was not FileNotFound"
        );
        moved.assert_async().await;
    }

    /// The filer's listing as `listDirectoryHandler` writes it for
    /// `Accept: application/json`: each entry is the filer's `Entry`, its
    /// kind in `Mode` (`os.ModeDir` for a directory), and no `IsDirectory`
    /// key anywhere.
    const GIT_DIRECTORY_LISTING: &str = r#"{"Version":"30GB 3.97","Path":"/tenant/vol/repo/.git","Entries":[{"FullPath":"/tenant/vol/repo/.git/config","Mtime":"2026-10-11T16:40:46Z","Crtime":"2026-10-11T16:40:46Z","Ctime":"0001-01-01T00:00:00Z","Atime":"0001-01-01T00:00:00Z","Mode":420,"Uid":0,"Gid":0,"Mime":"","TtlSec":0,"UserName":"","GroupNames":null,"SymlinkTarget":"","Md5":null,"FileSize":92,"Rdev":0,"Inode":0,"Extended":null,"chunks":[{"file_id":"3,01637037d6","size":92,"modified_ts_ns":1760200846000000000}],"HardLinkId":null,"HardLinkCounter":0,"Content":null,"Remote":null,"Quota":0,"WORMEnforcedAtTsNs":0},{"FullPath":"/tenant/vol/repo/.git/hooks","Mtime":"2026-10-11T16:40:46Z","Crtime":"2026-10-11T16:40:46Z","Ctime":"0001-01-01T00:00:00Z","Atime":"0001-01-01T00:00:00Z","Mode":2147484141,"Uid":0,"Gid":0,"Mime":"","TtlSec":0,"UserName":"","GroupNames":null,"SymlinkTarget":"","Md5":null,"FileSize":0,"Rdev":0,"Inode":0,"Extended":null,"HardLinkId":null,"HardLinkCounter":0,"Content":null,"Remote":null,"Quota":0,"WORMEnforcedAtTsNs":0}],"Limit":100000,"LastFileName":"hooks","ShouldDisplayLoadMore":false,"EmptyFolder":false}"#;

    async fn filer_listing(path: &str, listing: &str) -> mockito::ServerGuard {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", path)
            .match_query(mockito::Matcher::Exact("limit=1000".into()))
            .match_header("accept", "application/json")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(listing)
            .create_async()
            .await;
        server
    }

    /// How a filer loses its first answer.
    #[derive(Debug, Clone, Copy)]
    enum Lost {
        /// The connection closes before any answer.
        Whole,
        /// The connection closes in the middle of the body.
        InTheBody,
        /// The filer answers 503.
        Unavailable,
    }

    /// A filer that loses its first answer as `lost` says and answers every
    /// later request 200 with `body`. Returns its URL and the number of
    /// requests it was sent.
    async fn filer_losing_its_first_answer(
        lost: Lost,
        body: &'static str,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = asked.clone();
        tokio::spawn(async move {
            while let Ok((mut connection, _)) = listener.accept().await {
                let mut request = Vec::new();
                let mut part = [0u8; 1024];
                while !request.windows(4).any(|end| end == b"\r\n\r\n") {
                    match connection.read(&mut part).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => request.extend_from_slice(&part[..read]),
                    }
                }
                if request.is_empty() {
                    continue;
                }
                let first = counted.fetch_add(1, Ordering::SeqCst) == 0;
                let whole = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let answer = match lost {
                    _ if !first => whole.as_str(),
                    Lost::Whole => "",
                    Lost::InTheBody => &whole[..whole.len() - 2],
                    Lost::Unavailable => {
                        "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    }
                };
                let _ = connection.write_all(answer.as_bytes()).await;
                let _ = connection.shutdown().await;
            }
        });
        (url, asked)
    }

    const EVERY_LOSS: [Lost; 3] = [Lost::Whole, Lost::InTheBody, Lost::Unavailable];

    /// ITEM-566: the filer was asked once, so one lost answer reached a step
    /// that read its own files as "Input/output error".
    #[tokio::test]
    async fn a_read_survives_one_lost_answer() {
        for lost in EVERY_LOSS {
            let (url, asked) = filer_losing_its_first_answer(lost, "hello").await;
            let handle = FileHandle(b"/tenant/vol/f".to_vec());
            let read = SeaweedFSAdapter::new(url).read_at(&handle, 0, 5).await;
            assert_eq!(read, Ok(b"hello".to_vec()), "{lost:?}");
            assert_eq!(asked.load(Ordering::SeqCst), 2, "{lost:?}");
        }
    }

    #[tokio::test]
    async fn a_stat_survives_one_lost_answer() {
        for lost in EVERY_LOSS {
            let (url, asked) = filer_losing_its_first_answer(lost, DIRECTORY_METADATA).await;
            let stat = SeaweedFSAdapter::new(url)
                .stat("/tenant/vol/repo/.git")
                .await;
            assert_eq!(
                stat.map(|attributes| attributes.file_type),
                Ok(FileType::Directory),
                "{lost:?}"
            );
            assert_eq!(asked.load(Ordering::SeqCst), 2, "{lost:?}");
        }
    }

    #[tokio::test]
    async fn a_listing_survives_one_lost_answer() {
        for lost in EVERY_LOSS {
            let (url, asked) = filer_losing_its_first_answer(lost, GIT_DIRECTORY_LISTING).await;
            let listed = SeaweedFSAdapter::new(url)
                .readdir("/tenant/vol/repo/.git")
                .await;
            assert_eq!(listed.map(|entries| entries.len()), Ok(2), "{lost:?}");
            assert_eq!(asked.load(Ordering::SeqCst), 2, "{lost:?}");
        }
    }

    /// An answer that will not change is asked for once, and a filer that
    /// goes on failing is named with its status after a few tries.
    #[tokio::test]
    async fn a_read_is_not_asked_again_without_end() {
        let mut server = mockito::Server::new_async().await;
        let absent = server
            .mock("GET", "/tenant/vol/absent")
            .with_status(404)
            .expect(1)
            .create_async()
            .await;
        let failing = server
            .mock("GET", "/tenant/vol/failing")
            .with_status(500)
            .expect(4)
            .create_async()
            .await;
        let adapter = SeaweedFSAdapter::new(server.url());

        let read = |path: &str| {
            let handle = FileHandle(path.as_bytes().to_vec());
            let adapter = &adapter;
            async move { adapter.read_at(&handle, 0, 5).await }
        };
        assert_eq!(
            read("/tenant/vol/absent").await,
            Err(StorageError::FileNotFound("/tenant/vol/absent".into()))
        );
        let refused = read("/tenant/vol/failing").await.unwrap_err().to_string();
        assert!(
            refused.contains("/tenant/vol/failing") && refused.contains("500"),
            "{refused}"
        );
        absent.assert_async().await;
        failing.assert_async().await;
    }

    /// Regression (seaweedfs-readdir-isdirectory-key): the listing's kind was
    /// read from an `IsDirectory` key the filer never sends, so every entry
    /// was listed as a file.
    #[tokio::test]
    async fn readdir_reports_the_kind_the_filers_mode_carries() {
        let server = filer_listing("/tenant/vol/repo/.git", GIT_DIRECTORY_LISTING).await;

        let entries = SeaweedFSAdapter::new(server.url())
            .readdir("/tenant/vol/repo/.git")
            .await
            .expect("readdir of the filer's listing");

        let kinds: Vec<(String, FileType)> =
            entries.into_iter().map(|e| (e.name, e.file_type)).collect();
        assert_eq!(
            kinds,
            vec![
                ("config".to_string(), FileType::File),
                ("hooks".to_string(), FileType::Directory),
            ],
            "the listing's kinds were not read from each entry's Mode"
        );
    }

    /// `list_directories` keeps exactly the entries whose `Mode` marks a
    /// directory.
    #[tokio::test]
    async fn list_directories_keeps_the_entries_the_filers_mode_marks_as_directories() {
        let server = filer_listing("/tenant/vol/repo/.git", GIT_DIRECTORY_LISTING).await;

        let dirs = SeaweedFSAdapter::new(server.url())
            .list_directories("/tenant/vol/repo/.git")
            .await
            .expect("list_directories of the filer's listing");

        assert_eq!(
            dirs,
            vec!["/tenant/vol/repo/.git/hooks".to_string()],
            "the directories were not those whose Mode carries ModeDir"
        );
    }

    /// A filer that holds `/tenant/vol` in two pages: "a.txt" and "b.txt",
    /// then what `second` answers for the page after "b.txt".
    async fn filer_with_two_pages(
        (status, body): (usize, String),
    ) -> (mockito::ServerGuard, mockito::Mock) {
        let mut server = mockito::Server::new_async().await;
        let entries = [("a.txt", Some(1)), ("b.txt", Some(2))];
        server
            .mock("GET", "/tenant/vol")
            .match_query(mockito::Matcher::Exact("limit=1000".into()))
            .match_header("accept", "application/json")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(usage_listing("/tenant/vol", &entries, "b.txt", true))
            .create_async()
            .await;
        let second = server
            .mock("GET", "/tenant/vol")
            .match_query(mockito::Matcher::UrlEncoded(
                "lastFileName".into(),
                "b.txt".into(),
            ))
            .match_header("accept", "application/json")
            .with_status(status)
            .with_header("content-type", "application/json")
            .with_body(body)
            .expect(1)
            .create_async()
            .await;
        (server, second)
    }

    /// ITEM-481: the listing of a directory longer than one page of the filer
    /// ended with its first page, and nothing said so.
    #[tokio::test]
    async fn a_directory_of_two_pages_is_listed_whole() {
        let last_page = || {
            let entries = [("c", None), ("d.txt", Some(4))];
            (200, usage_listing("/tenant/vol", &entries, "d.txt", false))
        };

        let (server, second) = filer_with_two_pages(last_page()).await;
        let entries = SeaweedFSAdapter::new(server.url())
            .readdir("/tenant/vol")
            .await
            .expect("both pages are read");
        let listed: Vec<(&str, FileType)> = entries
            .iter()
            .map(|e| (e.name.as_str(), e.file_type))
            .collect();
        assert_eq!(
            listed,
            [
                ("a.txt", FileType::File),
                ("b.txt", FileType::File),
                ("c", FileType::Directory),
                ("d.txt", FileType::File),
            ]
        );
        second.assert_async().await;

        let (server, second) = filer_with_two_pages(last_page()).await;
        let directories = SeaweedFSAdapter::new(server.url())
            .list_directories("/tenant/vol")
            .await;
        assert_eq!(directories, Ok(vec!["/tenant/vol/c".to_string()]));
        second.assert_async().await;
    }

    /// A directory whose second page cannot be read is an error, never its
    /// first page alone (ITEM-481).
    #[tokio::test]
    async fn a_directory_whose_second_page_fails_is_not_listed_in_part() {
        for second in [
            (403, "refused".to_string()),
            (200, "not a listing".to_string()),
            // A page that names no new last entry would be asked for again
            // without end.
            (
                200,
                usage_listing("/tenant/vol", &[("b.txt", Some(2))], "b.txt", true),
            ),
            // The filer says that there is more and sends nothing.
            (200, usage_listing("/tenant/vol", &[], "", true)),
        ] {
            let (server, _second) = filer_with_two_pages(second).await;

            let listed = SeaweedFSAdapter::new(server.url())
                .readdir("/tenant/vol")
                .await
                .map(|entries| entries.len());

            assert!(listed.is_err(), "listed {listed:?} entries");
        }
    }

    /// A directory past the bound is refused, not cut (ITEM-481).
    #[tokio::test]
    async fn a_directory_past_the_bound_is_refused() {
        for (max_entries, listed) in [(3, Ok(3)), (2, Err(StorageError::TooManyEntries(2)))] {
            let last_page = usage_listing("/tenant/vol", &[("c.txt", Some(3))], "c.txt", false);
            let (server, _second) = filer_with_two_pages((200, last_page)).await;

            let names = SeaweedFSAdapter::new(server.url())
                .whole_listing("/tenant/vol", max_entries, |e| Some(e.full_path))
                .await;

            assert_eq!(names.map(|names| names.len()), listed);
        }
    }

    /// The longest listing stays within 100 MB: every name 255 bytes long,
    /// each entry held twice (ITEM-481).
    #[test]
    fn the_longest_listing_stays_within_a_hundred_megabytes() {
        // The vector that grew by doubling, the name, the allocator's share.
        let entry = 2 * std::mem::size_of::<DirEntry>() + 255 + 16;
        let listing = 2 * entry * LISTING_MAX_ENTRIES;

        assert!(listing <= 100_000_000, "{listing} bytes");
    }

    /// An empty directory's listing: the filer writes `"Entries":null` (its
    /// entries are a nil slice), and a listing may carry no `Entries` key at
    /// all, or an entry with no `Mtime` or `Mode`. Each decodes.
    #[tokio::test]
    async fn readdir_decodes_a_listing_with_no_entries_or_absent_keys() {
        for (listing, expected) in [
            (
                r#"{"Version":"30GB 3.97","Path":"/tenant/vol/repo/.git/hooks","Entries":null,"Limit":100000,"LastFileName":"","ShouldDisplayLoadMore":false,"EmptyFolder":true}"#,
                vec![],
            ),
            (r#"{"Path":"/tenant/vol/repo/.git/hooks"}"#, vec![]),
            (
                r#"{"Entries":[{"FullPath":"/tenant/vol/repo/.git/hooks/README"}]}"#,
                vec![("README".to_string(), FileType::File)],
            ),
        ] {
            let server = filer_listing("/tenant/vol/repo/.git/hooks", listing).await;

            let result = SeaweedFSAdapter::new(server.url())
                .readdir("/tenant/vol/repo/.git/hooks")
                .await
                .map(|entries| {
                    entries
                        .into_iter()
                        .map(|e| (e.name, e.file_type))
                        .collect::<Vec<_>>()
                });

            assert_eq!(result, Ok(expected), "the listing {listing} did not decode");
        }
    }

    /// Git's lockfile sequence through the `StorageProvider` trait, as a
    /// clone writes `.git/config`: create `config.lock`, write it, rename it
    /// over the existing `config` (the filer's move replaces an existing
    /// file, `moveSelfEntry`), then stat `config` and read the new size.
    #[tokio::test]
    async fn git_lockfile_sequence_replaces_the_destination() {
        let config = b"[core]\n\trepositoryformatversion = 0\n";
        let mut server = mockito::Server::new_async().await;
        let lock_created = server
            .mock("PUT", "/tenant/vol/repo/.git/config.lock")
            .match_query(mockito::Matcher::Exact("mode=644".into()))
            .match_body(mockito::Matcher::Exact(String::new()))
            .with_status(201)
            .expect(1)
            .create_async()
            .await;
        // The write at 0 reads the length of the file it writes: the empty
        // `config.lock` the create made, which the write covers whole.
        server
            .mock("GET", "/tenant/vol/repo/.git/config.lock")
            .match_query(mockito::Matcher::UrlEncoded(
                "metadata".into(),
                "true".into(),
            ))
            .with_status(200)
            .with_body(
                r#"{"FullPath":"/tenant/vol/repo/.git/config.lock","Mode":420,"FileSize":0}"#,
            )
            .create_async()
            .await;
        let lock_written = server
            .mock("PUT", "/tenant/vol/repo/.git/config.lock")
            .match_query(mockito::Matcher::Exact("mode=644".into()))
            .match_body(mockito::Matcher::Exact(
                String::from_utf8(config.to_vec()).unwrap(),
            ))
            .with_status(201)
            .expect(1)
            .create_async()
            .await;
        let moved = filer_moving(
            &mut server,
            "/tenant/vol/repo/.git/config.lock",
            "/tenant/vol/repo/.git/config",
            204,
            "",
        )
        .await;
        let config_metadata = format!(
            r#"{{"FullPath":"/tenant/vol/repo/.git/config","Mtime":"2026-10-11T16:40:46Z","Mode":420,"FileSize":{}}}"#,
            config.len()
        );
        server
            .mock("GET", "/tenant/vol/repo/.git/config")
            .match_query(mockito::Matcher::UrlEncoded(
                "metadata".into(),
                "true".into(),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(&config_metadata)
            .create_async()
            .await;

        let provider: Box<dyn StorageProvider> = Box::new(SeaweedFSAdapter::new(server.url()));
        let handle = provider
            .create_file("/tenant/vol/repo/.git/config.lock", 0o644)
            .await
            .expect("create config.lock");
        let written = provider
            .write_at(&handle, 0, config)
            .await
            .expect("write config.lock");
        provider
            .rename(
                "/tenant/vol/repo/.git/config.lock",
                "/tenant/vol/repo/.git/config",
            )
            .await
            .expect("rename config.lock over config");
        let attrs = provider
            .stat("/tenant/vol/repo/.git/config")
            .await
            .expect("stat config");

        assert_eq!(written, config.len());
        assert_eq!(
            (attrs.file_type, attrs.size),
            (FileType::File, config.len() as u64),
            "config did not read the size written to config.lock"
        );
        lock_created.assert_async().await;
        lock_written.assert_async().await;
        moved.assert_async().await;
    }

    /// The filer's own mkdir: `POST <path>/` with no body, answered with
    /// `status` and `body` (`{"name":"<leaf>"}` with 201 for a directory it
    /// made, 409 `{"error":"dir <path> already exists"}` for a path it holds).
    async fn filer_making_directory(
        server: &mut mockito::ServerGuard,
        path: &str,
        status: usize,
        body: &str,
    ) -> mockito::Mock {
        server
            .mock("POST", format!("{path}/").as_str())
            .match_body(mockito::Matcher::Exact(String::new()))
            .with_status(status)
            .with_header("content-type", "application/json")
            .with_body(body)
            .expect(1)
            .create_async()
            .await
    }

    /// Regression (clone-work-tree-io-error, the end-to-end harness against a
    /// real filer on 2026-10-11): `create_directory` POSTed a multipart form
    /// `path=<dir>` to `/dir/`, which the filer took as an upload into its
    /// own `/dir` (201 `{"size":8}`) and which made nothing at `<dir>`
    /// (`GET <dir>?metadata=true` 404); what made the directory was a `.keep`
    /// file written into it, and every directory a clone made through the
    /// mount then held a `.keep` that `git status` listed as untracked and
    /// `git add -A` committed. A directory is made by the filer's own mkdir,
    /// one request with no body, and no file is written into it.
    #[tokio::test]
    async fn create_directory_is_the_filers_own_mkdir_and_writes_no_file() {
        let mut server = mockito::Server::new_async().await;
        let others = refuse_every_other_request(&mut server).await;
        let made = filer_making_directory(
            &mut server,
            "/tenant/vol/repo/src/lib",
            201,
            r#"{"name":"lib"}"#,
        )
        .await;
        let other_posts = server
            .mock("POST", mockito::Matcher::Any)
            .with_status(201)
            .with_body(r#"{"size":8}"#)
            .expect(0)
            .create_async()
            .await;

        let result = SeaweedFSAdapter::new(server.url())
            .create_directory("/tenant/vol/repo/src/lib")
            .await;

        assert_eq!(result, Ok(()), "the filer's mkdir answered 201");
        made.assert_async().await;
        other_posts.assert_async().await;
        for mock in others {
            mock.assert_async().await;
        }
    }

    /// A directory the filer already holds answers 409; making it again is
    /// not an error.
    #[tokio::test]
    async fn create_directory_of_a_directory_the_filer_holds_succeeds() {
        let mut server = mockito::Server::new_async().await;
        let made = filer_making_directory(
            &mut server,
            "/tenant/vol/repo",
            409,
            r#"{"error":"dir /tenant/vol/repo already exists"}"#,
        )
        .await;

        let result = SeaweedFSAdapter::new(server.url())
            .create_directory("/tenant/vol/repo")
            .await;

        assert_eq!(result, Ok(()), "the filer holds the directory already");
        made.assert_async().await;
    }

    /// A mkdir the filer refuses otherwise names its status and body.
    #[tokio::test]
    async fn create_directory_refused_by_the_filer_names_its_status_and_body() {
        let mut server = mockito::Server::new_async().await;
        filer_making_directory(
            &mut server,
            "/tenant/vol/repo",
            500,
            r#"{"error":"filer store unavailable"}"#,
        )
        .await;

        let result = SeaweedFSAdapter::new(server.url())
            .create_directory("/tenant/vol/repo")
            .await;

        assert_eq!(
            result,
            Err(StorageError::Unknown(
                r#"Failed to create directory /tenant/vol/repo: HTTP 500 Internal Server Error: {"error":"filer store unavailable"}"#
                    .to_string()
            ))
        );
    }

    /// Regression (clone-work-tree-io-error, the end-to-end harness against a
    /// real filer on 2026-10-11): `delete_directory` sent
    /// `DELETE /dir/?path=<dir>&recursive=true`, which the filer reads as a
    /// delete of its own `/dir` (204) and which leaves `<dir>` in place
    /// (`GET <dir>?metadata=true` 200), so `git rm -r src/lib` through the
    /// mount answered success and `src/lib` was still there. A directory is
    /// deleted by the filer's own delete of `<dir>/`, with everything in it.
    #[tokio::test]
    async fn delete_directory_is_the_filers_own_delete_of_the_directory() {
        let mut server = mockito::Server::new_async().await;
        let deleted = server
            .mock("DELETE", "/tenant/vol/repo/src/lib/")
            .match_query(mockito::Matcher::UrlEncoded(
                "recursive".into(),
                "true".into(),
            ))
            .with_status(204)
            .expect(1)
            .create_async()
            .await;
        let filers_own_dir = server
            .mock("DELETE", "/dir/")
            .match_query(mockito::Matcher::Any)
            .with_status(204)
            .expect(0)
            .create_async()
            .await;

        let result = SeaweedFSAdapter::new(server.url())
            .delete_directory("/tenant/vol/repo/src/lib")
            .await;

        assert_eq!(result, Ok(()), "the filer's delete answered 204");
        deleted.assert_async().await;
        filers_own_dir.assert_async().await;
    }

    /// ITEM-646: an empty folder is removed by the filer's own delete that
    /// does not recurse, and says so: a filer may be set to recurse when
    /// nothing is said. The filer refuses it for a folder with content,
    /// which is answered as such.
    #[tokio::test]
    async fn delete_empty_directory_never_asks_the_filer_to_recurse() {
        for (status, listed) in [(204, 0), (500, 1)] {
            let mut server = filer_listing("/t/v/d", GIT_DIRECTORY_LISTING).await;
            let deleted = server
                .mock("DELETE", "/t/v/d/")
                .match_query(mockito::Matcher::Exact("recursive=false".into()))
                .with_status(status)
                .expect(1)
                .create_async()
                .await;

            let answer = SeaweedFSAdapter::new(server.url())
                .delete_empty_directory("/t/v/d")
                .await;

            deleted.assert_async().await;
            match listed {
                0 => assert_eq!(answer, Ok(())),
                _ => assert_eq!(answer, Err(StorageError::NotEmpty("/t/v/d".to_string()))),
            }
        }
        let root = SeaweedFSAdapter::new("http://localhost:1")
            .delete_empty_directory("/")
            .await;
        assert!(
            matches!(root, Err(StorageError::InvalidPath(_))),
            "the filer's root: {root:?}"
        );
    }

    /// The filer's root is never deleted: a delete of `/` would be a delete
    /// of every volume.
    #[tokio::test]
    async fn delete_directory_of_the_filers_root_is_refused() {
        let mut server = mockito::Server::new_async().await;
        let any = server
            .mock("DELETE", mockito::Matcher::Any)
            .with_status(204)
            .expect(0)
            .create_async()
            .await;

        let result = SeaweedFSAdapter::new(server.url())
            .delete_directory("/")
            .await;

        assert!(
            matches!(result, Err(StorageError::InvalidPath(_))),
            "a delete of the filer's root was not refused: {result:?}"
        );
        any.assert_async().await;
    }

    /// ITEM-1516: a name holding `%`, a space and `#` reaches the filer as
    /// that name, each percent-encoded. Joined into the URL as it was, `#`
    /// began a fragment and `%2e%2e` was read as a parent folder (a dot
    /// segment in any spelling is now refused outright, below).
    #[tokio::test]
    async fn readdir_of_a_name_with_url_characters_asks_the_filer_for_that_name() {
        let server = filer_listing("/tenant/vol/100%25%20a%23b", GIT_DIRECTORY_LISTING).await;

        let entries = SeaweedFSAdapter::new(server.url())
            .readdir("/tenant/vol/100% a#b")
            .await
            .expect("readdir of the name `100% a#b`");

        assert_eq!(
            entries.len(),
            2,
            "the filer was not asked for the name itself"
        );
    }

    /// ITEM-1516: a path holding a dot segment, in any spelling, or a
    /// backslash, which an http URL reads as a separator, is refused before
    /// the filer is asked anything.
    #[tokio::test]
    async fn a_dot_segment_or_backslash_is_refused_before_any_request() {
        let mut server = mockito::Server::new_async().await;
        let mocks = refuse_every_other_request(&mut server).await;
        let adapter = SeaweedFSAdapter::new(server.url());

        for path in [
            "/tenant/vol/../other/f",
            "/tenant/vol/./f",
            "/tenant/vol/..\\other\\f",
            "/tenant/vol/a\\b",
        ] {
            let result = adapter.stat(path).await;
            assert!(
                matches!(result, Err(StorageError::InvalidPath(_))),
                "{path:?} was not refused: {result:?}"
            );
        }
        for mock in mocks {
            mock.assert_async().await;
        }
    }

    /// Regression for security audit 002 §4.22. A hostile / compromised
    /// filer returns a body larger than the per-response cap. The capped
    /// stream reader MUST return `Err` *before* materialising the full
    /// payload — verified by setting the cap below the body size and
    /// checking that the error is the cap-exceeded variant.
    #[tokio::test]
    async fn read_capped_body_rejects_oversize_response() {
        let mut server = mockito::Server::new_async().await;
        // 1 MiB body, 256 KiB cap. The cap-exceeded check must fire well
        // before the full body is consumed.
        let body = vec![0u8; 1024 * 1024];
        let cap: u64 = 256 * 1024;
        let _mock = server
            .mock("GET", "/big")
            .with_status(200)
            .with_body(body)
            .create_async()
            .await;

        let client = reqwest::Client::new();
        let resp = client
            .get(format!("{}/big", server.url()))
            .send()
            .await
            .expect("request");
        let result = read_capped_body(resp, cap).await;
        match result {
            Err(StorageError::Unknown(msg)) => {
                assert!(
                    msg.contains("exceeded") && msg.contains(&cap.to_string()),
                    "expected cap-exceeded error, got: {msg}"
                );
            }
            other => panic!("expected cap-exceeded Err, got {other:?}"),
        }
    }

    /// Companion test: a body smaller than the cap is returned in full.
    #[tokio::test]
    async fn read_capped_body_returns_body_under_cap() {
        let mut server = mockito::Server::new_async().await;
        let body = vec![0xABu8; 1024];
        let _mock = server
            .mock("GET", "/small")
            .with_status(200)
            .with_body(body.clone())
            .create_async()
            .await;

        let client = reqwest::Client::new();
        let resp = client
            .get(format!("{}/small", server.url()))
            .send()
            .await
            .expect("request");
        let got = read_capped_body(resp, 4096).await.expect("should succeed");
        assert_eq!(got, body);
    }

    // Integration tests require running SeaweedFS instance
    // Run these manually with: cargo test --package orchestrator --lib -- --ignored

    #[tokio::test]
    #[ignore]
    async fn integration_test_directory_lifecycle() {
        let adapter = SeaweedFSAdapter::new("http://localhost:8888");

        // Health check
        adapter.health_check().await.unwrap();

        // Create directory
        let path = "/test/integration/dir";
        adapter.create_directory(path).await.unwrap();

        // Test idempotency - creating same directory again should succeed
        adapter.create_directory(path).await.unwrap();

        // Set quota
        adapter.set_quota(path, 10_000_000).await.unwrap();

        // Get usage (should be 0 initially)
        let usage = adapter.get_usage(path).await.unwrap();
        assert_eq!(usage, 0);

        // Delete directory
        adapter.delete_directory(path).await.unwrap();

        // Verify deletion: the usage of a missing directory cannot be read
        let result = adapter.get_usage(path).await;
        assert!(matches!(result, Err(StorageError::UsageUnreadable(_))));
    }

    /// A filer whose entry at `path` holds `size` bytes, answering its
    /// metadata, and refusing any plain GET of the content: no write or
    /// truncate may read a file's content back.
    async fn filer_with_entry(
        server: &mut mockito::ServerGuard,
        path: &str,
        size: u64,
    ) -> mockito::Mock {
        server
            .mock("GET", path)
            .match_query(mockito::Matcher::UrlEncoded(
                "metadata".into(),
                "true".into(),
            ))
            .with_status(200)
            .with_body(format!(
                r#"{{"FullPath":"{path}","Mode":420,"FileSize":{size}}}"#
            ))
            .create_async()
            .await;
        server
            .mock("GET", path)
            .match_query(mockito::Matcher::Missing)
            .with_status(200)
            .expect(0)
            .create_async()
            .await
    }

    /// A filer with no entry at `path`.
    async fn filer_without_entry(server: &mut mockito::ServerGuard, path: &str) {
        server
            .mock("GET", path)
            .match_query(mockito::Matcher::Any)
            .with_status(404)
            .create_async()
            .await;
    }

    /// The one PUT of exactly `body` at `path`, at `offset` when given and
    /// otherwise as a whole-file PUT carrying the file's mode, 0644, and
    /// nothing else.
    async fn filer_expecting_put(
        server: &mut mockito::ServerGuard,
        path: &str,
        offset: Option<u64>,
        body: &[u8],
    ) -> mockito::Mock {
        let query = match offset {
            Some(offset) => mockito::Matcher::UrlEncoded("offset".into(), offset.to_string()),
            None => mockito::Matcher::Exact("mode=644".into()),
        };
        server
            .mock("PUT", path)
            .match_query(query)
            .match_body(mockito::Matcher::from(body.to_vec()))
            .with_status(201)
            .expect(1)
            .create_async()
            .await
    }

    /// `storage-faults` (d): a write read the whole file and wrote the whole
    /// file back, so writing a file of n chunks moved O(n²) bytes. A write
    /// past offset 0 is one offset PUT of only its own bytes, and reads
    /// nothing.
    #[tokio::test]
    async fn a_write_past_offset_zero_puts_only_its_bytes_at_its_offset() {
        let mut server = mockito::Server::new_async().await;
        let content = filer_with_entry(&mut server, "/v/pack", 10).await;
        let put = filer_expecting_put(&mut server, "/v/pack", Some(6), b"XY").await;
        let adapter = SeaweedFSAdapter::new(server.url());

        let written = adapter
            .write_at(&FileHandle(b"/v/pack".to_vec()), 6, b"XY")
            .await;

        assert_eq!(written, Ok(2));
        put.assert_async().await;
        content.assert_async().await;
    }

    /// The filer refuses an offset write that raced another write to the
    /// same entry and asks for it again; the adapter asks again, at the same
    /// offset with the same bytes.
    #[tokio::test]
    async fn an_offset_write_the_filer_asks_to_retry_is_sent_again() {
        let mut server = mockito::Server::new_async().await;
        let refused = server
            .mock("PUT", "/v/f")
            .match_query(mockito::Matcher::UrlEncoded("offset".into(), "4".into()))
            .match_body(mockito::Matcher::from(b"ab".to_vec()))
            .with_status(500)
            .with_body("entry changed concurrently; retry the request")
            .expect(1)
            .create_async()
            .await;
        let accepted = filer_expecting_put(&mut server, "/v/f", Some(4), b"ab").await;
        let adapter = SeaweedFSAdapter::new(server.url());

        let written = adapter
            .write_at(&FileHandle(b"/v/f".to_vec()), 4, b"ab")
            .await;

        assert_eq!(written, Ok(2));
        refused.assert_async().await;
        accepted.assert_async().await;
    }

    /// A write at offset 0 of a file the filer does not hold creates it with
    /// one whole-file PUT.
    #[tokio::test]
    async fn a_write_at_offset_zero_of_a_new_file_is_one_whole_file_put() {
        let mut server = mockito::Server::new_async().await;
        filer_without_entry(&mut server, "/v/new").await;
        let put = filer_expecting_put(&mut server, "/v/new", None, b"hello").await;
        let adapter = SeaweedFSAdapter::new(server.url());

        let written = adapter
            .write_at(&FileHandle(b"/v/new".to_vec()), 0, b"hello")
            .await;

        assert_eq!(written, Ok(5));
        put.assert_async().await;
    }

    /// A write at offset 0 as long as the file or longer covers all of it,
    /// so it is one whole-file PUT and reads nothing.
    #[tokio::test]
    async fn a_write_at_offset_zero_covering_the_file_is_one_whole_file_put() {
        let mut server = mockito::Server::new_async().await;
        let content = filer_with_entry(&mut server, "/v/f", 3).await;
        let put = filer_expecting_put(&mut server, "/v/f", None, b"abcd").await;
        let adapter = SeaweedFSAdapter::new(server.url());

        let written = adapter
            .write_at(&FileHandle(b"/v/f".to_vec()), 0, b"abcd")
            .await;

        assert_eq!(written, Ok(4));
        put.assert_async().await;
        content.assert_async().await;
    }

    /// ITEM-1418: a whole-file `PUT` replaces the filer's entry, so a
    /// rewrite of an executable file carries its mode again and the file
    /// stays 0755 (ADR-036 Update `file-modes-2026-12-22`, M2).
    #[tokio::test]
    async fn a_whole_file_rewrite_keeps_an_executable_files_mode() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/v/run.sh")
            .match_query(mockito::Matcher::UrlEncoded(
                "metadata".into(),
                "true".into(),
            ))
            .with_status(200)
            .with_body(r#"{"FullPath":"/v/run.sh","Mode":493,"FileSize":3}"#)
            .create_async()
            .await;
        let put = server
            .mock("PUT", "/v/run.sh")
            .match_query(mockito::Matcher::Exact("mode=755".into()))
            .match_body(mockito::Matcher::from(b"echo".to_vec()))
            .with_status(201)
            .expect(1)
            .create_async()
            .await;
        let adapter = SeaweedFSAdapter::new(server.url());

        let written = adapter
            .write_at(&FileHandle(b"/v/run.sh".to_vec()), 0, b"echo")
            .await;

        assert_eq!(written, Ok(4));
        put.assert_async().await;
    }

    /// A write of no bytes asks the filer nothing.
    #[tokio::test]
    async fn a_write_of_no_bytes_sends_no_request() {
        let mut server = mockito::Server::new_async().await;
        let any = server
            .mock("PUT", mockito::Matcher::Any)
            .expect(0)
            .create_async()
            .await;
        let adapter = SeaweedFSAdapter::new(server.url());

        let written = adapter
            .write_at(&FileHandle(b"/v/f".to_vec()), 7, b"")
            .await;

        assert_eq!(written, Ok(0));
        any.assert_async().await;
    }

    /// A refused offset write is an error naming the filer's answer.
    #[tokio::test]
    async fn a_refused_offset_write_is_an_error() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("PUT", "/v/f")
            .match_query(mockito::Matcher::Any)
            .with_status(507)
            .with_body("no space")
            .create_async()
            .await;
        let adapter = SeaweedFSAdapter::new(server.url());

        let written = adapter
            .write_at(&FileHandle(b"/v/f".to_vec()), 3, b"x")
            .await;

        assert!(
            written.is_err(),
            "the refused write was reported written: {written:?}"
        );
    }

    /// `truncate` beyond the length writes one zero byte at the new last
    /// offset, reading nothing; the filer reads the gap as zeros.
    #[tokio::test]
    async fn truncate_beyond_the_length_writes_one_zero_byte_at_the_new_end() {
        let mut server = mockito::Server::new_async().await;
        let content = filer_with_entry(&mut server, "/v/f", 2).await;
        let put = filer_expecting_put(&mut server, "/v/f", Some(4), b"\0").await;
        let adapter = SeaweedFSAdapter::new(server.url());

        assert_eq!(adapter.truncate("/v/f", 5).await, Ok(()));
        put.assert_async().await;
        content.assert_async().await;
    }

    /// `truncate` to 0 is one whole-file PUT of nothing.
    #[tokio::test]
    async fn truncate_to_zero_is_one_empty_put() {
        let mut server = mockito::Server::new_async().await;
        let content = filer_with_entry(&mut server, "/v/f", 9).await;
        let put = filer_expecting_put(&mut server, "/v/f", None, b"").await;
        let adapter = SeaweedFSAdapter::new(server.url());

        assert_eq!(adapter.truncate("/v/f", 0).await, Ok(()));
        put.assert_async().await;
        content.assert_async().await;
    }

    /// `truncate` to the length changes nothing.
    #[tokio::test]
    async fn truncate_to_the_length_writes_nothing() {
        let mut server = mockito::Server::new_async().await;
        filer_with_entry(&mut server, "/v/f", 4).await;
        let put = server
            .mock("PUT", mockito::Matcher::Any)
            .expect(0)
            .create_async()
            .await;
        let adapter = SeaweedFSAdapter::new(server.url());

        assert_eq!(adapter.truncate("/v/f", 4).await, Ok(()));
        put.assert_async().await;
    }

    /// `truncate` of a missing file is not found.
    #[tokio::test]
    async fn truncate_of_a_missing_file_is_not_found() {
        let mut server = mockito::Server::new_async().await;
        filer_without_entry(&mut server, "/v/f").await;
        let adapter = SeaweedFSAdapter::new(server.url());

        assert_eq!(
            adapter.truncate("/v/f", 4).await,
            Err(StorageError::FileNotFound("/v/f".to_string()))
        );
    }

    /// Proof 19's `fs.read` of an empty `test/__init__.py` (run `ebd5f9ae`):
    /// a range whose first byte is 0 cannot be satisfied by a file of no
    /// bytes, so the filer answers 416, which was a storage error naming the
    /// filer path. An empty file reads as empty, as the local provider reads
    /// it (AEGIS ADR-048, Update of 2026-10-15).
    #[tokio::test]
    async fn read_at_of_an_empty_file_reads_empty() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("GET", "/aegis/volumes/x/test/__init__.py")
            .match_header("range", "bytes=0-10485759")
            .with_status(416)
            .with_header("content-range", "bytes */0")
            .create_async()
            .await;

        let adapter = SeaweedFSAdapter::new(server.url());
        let handle = FileHandle(b"/aegis/volumes/x/test/__init__.py".to_vec());
        let read = adapter.read_at(&handle, 0, 10 * 1024 * 1024).await;
        assert_eq!(read, Ok(Vec::new()), "an empty file must read as empty");
    }

    /// A read of no bytes reads nothing and asks the filer nothing: the
    /// range `offset..=offset + length - 1` has no last byte for a length of
    /// 0 (and overflowed at offset 0).
    #[tokio::test]
    async fn read_at_of_length_zero_sends_no_request() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/aegis/volumes/x/empty")
            .expect(0)
            .create_async()
            .await;

        let adapter = SeaweedFSAdapter::new(server.url());
        let handle = FileHandle(b"/aegis/volumes/x/empty".to_vec());
        let read = adapter.read_at(&handle, 0, 0).await;
        assert_eq!(read, Ok(Vec::new()), "a read of no bytes reads nothing");
        mock.assert_async().await;
    }

    // ---- AegisFSAL's read cache (seaweedfs_metadata_cache) ----

    async fn metadata_mock(
        server: &mut mockito::ServerGuard,
        path: &str,
        status: usize,
        body: &str,
        times: usize,
    ) -> mockito::Mock {
        server
            .mock("GET", path)
            .match_query(mockito::Matcher::UrlEncoded(
                "metadata".into(),
                "true".into(),
            ))
            .with_status(status)
            .with_header("content-type", "application/json")
            .with_body(body)
            .expect(times)
            .create_async()
            .await
    }

    async fn listing_mock(
        server: &mut mockito::ServerGuard,
        path: &str,
        times: usize,
    ) -> mockito::Mock {
        server
            .mock("GET", path)
            .match_query(mockito::Matcher::Exact("limit=1000".into()))
            .match_header("accept", "application/json")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(GIT_DIRECTORY_LISTING)
            .expect(times)
            .create_async()
            .await
    }

    async fn accept(
        server: &mut mockito::ServerGuard,
        method: &str,
        path: &str,
        status: usize,
    ) -> mockito::Mock {
        server
            .mock(method, path)
            .match_query(mockito::Matcher::Any)
            .with_status(status)
            .create_async()
            .await
    }

    /// A file's size and time are read from the filer's entry, the same
    /// answer that tells a file from a directory: no HEAD follows it
    /// (`storage-faults`, 2026-12-13: a HEAD per stat of every file a
    /// checkout writes).
    #[tokio::test]
    async fn a_files_stat_is_its_entrys_size_and_time_with_no_head() {
        let mut server = mockito::Server::new_async().await;
        let entry = r#"{"FullPath":"/t/v/repo/HEAD","Mtime":"2026-10-11T14:27:33Z","Mode":420,"FileSize":23,"chunks":[]}"#;
        let m = metadata_mock(&mut server, "/t/v/repo/HEAD", 200, entry, 1).await;
        let heads = server
            .mock("HEAD", mockito::Matcher::Any)
            .with_status(200)
            .expect(0)
            .create_async()
            .await;

        let attrs = SeaweedFSAdapter::new(server.url())
            .stat("/t/v/repo/HEAD")
            .await
            .expect("stat of an existing file");

        assert_eq!(
            (attrs.file_type, attrs.size, attrs.mtime),
            (FileType::File, 23, 1_791_728_853)
        );
        m.assert_async().await;
        heads.assert_async().await;
    }

    /// Making a directory the read cache holds as one asks the filer for
    /// it once and makes nothing: a checkout makes every file's parent, file
    /// after file (`storage-faults`, 2026-12-13: one mkdir per file written).
    #[tokio::test]
    async fn making_a_directory_the_cache_holds_as_one_sends_no_mkdir() {
        let mut server = mockito::Server::new_async().await;
        let m = metadata_mock(&mut server, "/t/v/repo/src", 200, DIRECTORY_METADATA, 1).await;
        let mkdirs = server
            .mock("POST", mockito::Matcher::Any)
            .with_status(201)
            .expect(0)
            .create_async()
            .await;
        let adapter = SeaweedFSAdapter::new(server.url()).with_live_cache();
        for _ in 0..3 {
            adapter
                .create_directory("/t/v/repo/src")
                .await
                .expect("the directory is there");
        }
        m.assert_async().await;
        mkdirs.assert_async().await;
    }

    /// A directory the filer has no entry for is made by its mkdir.
    #[tokio::test]
    async fn making_a_directory_the_cache_knows_is_absent_sends_the_mkdir() {
        let mut server = mockito::Server::new_async().await;
        let m = metadata_mock(&mut server, "/t/v/repo/src", 404, "", 1).await;
        let made = filer_making_directory(&mut server, "/t/v/repo/src", 201, "{}").await;
        let adapter = SeaweedFSAdapter::new(server.url()).with_live_cache();
        adapter
            .create_directory("/t/v/repo/src")
            .await
            .expect("made");
        m.assert_async().await;
        made.assert_async().await;
    }

    /// Without the filer's events nothing is read from the cache, and
    /// making a directory is the mkdir alone, as before.
    #[tokio::test]
    async fn without_the_filers_events_making_a_directory_is_the_mkdir_alone() {
        let mut server = mockito::Server::new_async().await;
        let lookups = metadata_mock(&mut server, "/t/v/repo/src", 200, DIRECTORY_METADATA, 0).await;
        let made = filer_making_directory(&mut server, "/t/v/repo/src", 409, "{}").await;
        SeaweedFSAdapter::new(server.url())
            .create_directory("/t/v/repo/src")
            .await
            .expect("already there");
        lookups.assert_async().await;
        made.assert_async().await;
    }

    #[tokio::test]
    async fn a_second_stat_asks_the_filer_nothing_while_the_cache_is_live() {
        let mut server = mockito::Server::new_async().await;
        let m = metadata_mock(&mut server, "/t/v/.git", 200, DIRECTORY_METADATA, 1).await;
        let adapter = SeaweedFSAdapter::new(server.url()).with_live_cache();
        for _ in 0..2 {
            let attrs = adapter.stat("/t/v/.git").await.expect("stat");
            assert_eq!(attrs.file_type, FileType::Directory);
        }
        m.assert_async().await;
    }

    #[tokio::test]
    async fn without_the_filers_events_every_stat_asks_the_filer() {
        let mut server = mockito::Server::new_async().await;
        let m = metadata_mock(&mut server, "/t/v/.git", 200, DIRECTORY_METADATA, 2).await;
        // No gRPC behind the mock: the subscription never holds, the cache
        // is never live.
        let adapter = SeaweedFSAdapter::new(server.url());
        for _ in 0..2 {
            adapter.stat("/t/v/.git").await.expect("stat");
        }
        m.assert_async().await;
    }

    #[tokio::test]
    async fn a_path_the_filer_has_no_entry_for_is_remembered_as_absent() {
        let mut server = mockito::Server::new_async().await;
        let m = metadata_mock(&mut server, "/t/v/missing", 404, "", 1).await;
        let adapter = SeaweedFSAdapter::new(server.url()).with_live_cache();
        for _ in 0..2 {
            assert!(matches!(
                adapter.stat("/t/v/missing").await,
                Err(StorageError::FileNotFound(_))
            ));
        }
        m.assert_async().await;
    }

    #[tokio::test]
    async fn a_file_this_core_makes_is_asked_of_the_filer_again() {
        let mut server = mockito::Server::new_async().await;
        let m = metadata_mock(&mut server, "/t/v/new", 404, "", 2).await;
        accept(&mut server, "PUT", "/t/v/new", 201).await;
        let adapter = SeaweedFSAdapter::new(server.url()).with_live_cache();
        let _ = adapter.stat("/t/v/new").await;
        adapter
            .create_file("/t/v/new", 0o644)
            .await
            .expect("create");
        let _ = adapter.stat("/t/v/new").await;
        m.assert_async().await;
    }

    #[tokio::test]
    async fn a_failed_change_is_asked_of_the_filer_again_too() {
        let mut server = mockito::Server::new_async().await;
        let m = metadata_mock(&mut server, "/t/v/f", 404, "", 2).await;
        accept(&mut server, "DELETE", "/t/v/f", 500).await;
        let adapter = SeaweedFSAdapter::new(server.url()).with_live_cache();
        let _ = adapter.stat("/t/v/f").await;
        assert!(adapter.delete_file("/t/v/f").await.is_err());
        let _ = adapter.stat("/t/v/f").await;
        m.assert_async().await;
    }

    #[tokio::test]
    async fn a_second_listing_asks_the_filer_nothing_until_a_file_is_made_in_it() {
        let mut server = mockito::Server::new_async().await;
        let m = listing_mock(&mut server, "/t/v/repo/.git", 2).await;
        accept(&mut server, "PUT", "/t/v/repo/.git/HEAD", 201).await;
        let adapter = SeaweedFSAdapter::new(server.url()).with_live_cache();
        adapter
            .readdir("/t/v/repo/.git")
            .await
            .expect("first listing");
        adapter
            .readdir("/t/v/repo/.git")
            .await
            .expect("from the cache");
        adapter
            .create_file("/t/v/repo/.git/HEAD", 0o644)
            .await
            .expect("create");
        adapter
            .readdir("/t/v/repo/.git")
            .await
            .expect("asked again");
        m.assert_async().await;
    }

    #[tokio::test]
    async fn deleting_a_directory_forgets_everything_under_it() {
        let mut server = mockito::Server::new_async().await;
        let m = metadata_mock(&mut server, "/t/v/d/.git", 200, DIRECTORY_METADATA, 2).await;
        accept(&mut server, "DELETE", "/t/v/d/", 204).await;
        accept(&mut server, "DELETE", "/t/v/d", 204).await;
        let adapter = SeaweedFSAdapter::new(server.url()).with_live_cache();
        adapter.stat("/t/v/d/.git").await.expect("stat");
        let _ = adapter.delete_directory("/t/v/d").await;
        let _ = adapter.stat("/t/v/d/.git").await;
        m.assert_async().await;
    }

    #[tokio::test]
    async fn a_rename_forgets_both_names() {
        let mut server = mockito::Server::new_async().await;
        let from = metadata_mock(&mut server, "/t/v/a", 404, "", 2).await;
        let to = metadata_mock(&mut server, "/t/v/b", 404, "", 2).await;
        accept(&mut server, "POST", "/t/v/b", 204).await;
        let adapter = SeaweedFSAdapter::new(server.url()).with_live_cache();
        for _ in 0..2 {
            let _ = adapter.stat("/t/v/a").await;
            let _ = adapter.stat("/t/v/b").await;
            let _ = adapter.rename("/t/v/a", "/t/v/b").await;
        }
        from.assert_async().await;
        to.assert_async().await;
    }

    #[tokio::test]
    async fn a_write_decides_on_the_filers_length_not_the_caches() {
        let mut server = mockito::Server::new_async().await;
        // stat fills the cache; the write at 0 asks the filer itself.
        let m = metadata_mock(&mut server, "/t/v/f", 404, "", 2).await;
        accept(&mut server, "PUT", "/t/v/f", 201).await;
        let adapter = SeaweedFSAdapter::new(server.url()).with_live_cache();
        let _ = adapter.stat("/t/v/f").await;
        let handle = FileHandle(b"/t/v/f".to_vec());
        adapter.write_at(&handle, 0, b"x").await.expect("write");
        m.assert_async().await;
    }
}
