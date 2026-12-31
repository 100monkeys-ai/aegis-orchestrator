// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The signed links a tree's listing gives (AEGIS ADR-147 Update
//! `tree-by-signed-links-2026-12-23`): `trees.materialize` names, for each
//! file, a link to its bytes in Carbon Forge's store. A run's start reads
//! them there, so its files count against no token's call limit.
//!
//! A link is read with no credential, only from an `https` host the node
//! names in `spec.trees.blob_hosts`. It is a secret while it lives: nothing
//! here puts one in a log line or an error.

use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::{Semaphore, SemaphorePermit};

/// Why a link's bytes were not read. It never holds the link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkFailure {
    /// The store did not answer.
    NoAnswer,
    /// It answered something other than the file, as an expired link does.
    NotTheFile(String),
    /// Its time had passed, or nearly, before its turn: it was not asked for.
    Expired,
}

/// How many files of one tree are read from their links and written at once,
/// where `spec.trees.files_at_once` names no other number.
pub const TREE_FILES_AT_ONCE: usize = 32;

/// The most bytes the files read at once hold, over all the copies on this
/// node. A file larger than this is read alone.
pub const TREE_BYTES_AT_ONCE: u32 = 256 * 1024 * 1024;

/// Reads one link's bytes: a plain GET, no redirect followed.
#[async_trait]
pub trait LinkedBlobReader: Send + Sync {
    /// The `size` bytes behind `link`, and never more than that.
    async fn read(&self, link: &url::Url, size: u64) -> Result<Vec<u8>, LinkFailure>;
}

/// Where a tree's links may be read, and what reads them.
#[derive(Clone)]
pub struct TreeLinks {
    hosts: Vec<String>,
    reader: Arc<dyn LinkedBlobReader>,
    files_at_once: usize,
    bytes_at_once: u32,
    /// What is left of `bytes_at_once`, for every copy on the node.
    room: Arc<Semaphore>,
}

impl TreeLinks {
    /// Links to `hosts` alone, read by `reader`. A host is a name with no
    /// scheme, port or path.
    pub fn new(hosts: &[String], reader: Arc<dyn LinkedBlobReader>) -> Result<Self, String> {
        for host in hosts {
            let named = url::Url::parse(&format!("https://{host}/"))
                .ok()
                .and_then(|url| url.host_str().map(str::to_string));
            if named.as_deref() != Some(host.as_str()) {
                return Err(format!(
                    "spec.trees.blob_hosts names '{host}', which is not a host name such as store.example.com"
                ));
            }
        }
        Ok(Self {
            hosts: hosts.to_vec(),
            reader,
            files_at_once: TREE_FILES_AT_ONCE,
            bytes_at_once: TREE_BYTES_AT_ONCE,
            room: Arc::new(Semaphore::new(TREE_BYTES_AT_ONCE as usize)),
        })
    }

    /// These links, `files` of one tree read at once and `bytes` held at once
    /// by all of them.
    pub fn at_once(self, files: usize, bytes: u32) -> Self {
        Self {
            files_at_once: files.max(1),
            bytes_at_once: bytes,
            room: Arc::new(Semaphore::new(bytes as usize)),
            ..self
        }
    }

    pub(super) fn files_at_once(&self) -> usize {
        self.files_at_once
    }

    /// Room for a file of `size` bytes, held until the answer is dropped. A
    /// file larger than all of it takes all of it.
    pub(super) async fn room_for(&self, size: u64) -> Option<SemaphorePermit<'_>> {
        let all = self.bytes_at_once;
        let bytes = u32::try_from(size).map_or(all, |size| size.min(all));
        // The room is never closed, so it always comes.
        self.room.acquire_many(bytes).await.ok()
    }

    /// `link` as a URL when it may be read: `https`, to a named host at its
    /// usual port, with no user in it.
    pub(super) fn admitted(&self, link: &str) -> Option<url::Url> {
        let url = url::Url::parse(link).ok()?;
        let named = url
            .host_str()
            .is_some_and(|host| self.hosts.iter().any(|named| named == host));
        let plain = url.scheme() == "https"
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none();
        (named && plain).then_some(url)
    }

    pub(super) fn reader(&self) -> &dyn LinkedBlobReader {
        self.reader.as_ref()
    }
}

/// The node's own reader.
pub struct HttpLinkedBlobReader {
    client: reqwest::Client,
}

impl HttpLinkedBlobReader {
    pub fn new() -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(120))
            .build()
            .map_err(|e| format!("the reader of trees' links was not made: {e}"))?;
        Ok(Self { client })
    }
}

#[async_trait]
impl LinkedBlobReader for HttpLinkedBlobReader {
    async fn read(&self, link: &url::Url, size: u64) -> Result<Vec<u8>, LinkFailure> {
        // An error of the client's names the URL, so none is passed on.
        let mut answer = self
            .client
            .get(link.clone())
            .send()
            .await
            .map_err(|_| LinkFailure::NoAnswer)?;
        if answer.status() != reqwest::StatusCode::OK {
            return Err(LinkFailure::NotTheFile(format!(
                "HTTP {}",
                answer.status().as_u16()
            )));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = answer.chunk().await.map_err(|_| LinkFailure::NoAnswer)? {
            if (bytes.len() + chunk.len()) as u64 > size {
                return Err(LinkFailure::NotTheFile(format!("more than {size} bytes")));
            }
            bytes.extend_from_slice(&chunk);
        }
        if bytes.len() as u64 != size {
            return Err(LinkFailure::NotTheFile(format!(
                "{} of {size} bytes",
                bytes.len()
            )));
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Answers one request with `answer`: the link to ask, and the request.
    async fn store(answer: &'static str) -> (url::Url, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let asked = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut part = [0; 1024];
            while !request.ends_with(b"\r\n\r\n") {
                let read = stream.read(&mut part).await.unwrap();
                assert!(read > 0, "the request ended early");
                request.extend_from_slice(&part[..read]);
            }
            stream.write_all(answer.as_bytes()).await.unwrap();
            String::from_utf8(request).unwrap()
        });
        let link = format!("http://127.0.0.1:{port}/blob?sig=secret");
        (url::Url::parse(&link).unwrap(), asked)
    }

    #[tokio::test]
    async fn a_link_is_read_with_no_credential() {
        let (link, asked) =
            store("HTTP/1.1 200 OK\r\ncontent-length: 4\r\nconnection: close\r\n\r\nfile").await;
        let read = HttpLinkedBlobReader::new().unwrap().read(&link, 4).await;
        assert_eq!(read, Ok(b"file".to_vec()));
        let request = asked.await.unwrap().to_lowercase();
        assert!(request.starts_with("get /blob?sig=secret"), "{request}");
        for header in ["authorization", "cookie", "referer", "user-agent"] {
            assert!(!request.contains(&format!("\n{header}:")), "{request}");
        }
    }

    #[tokio::test]
    async fn a_redirect_a_refusal_and_another_length_are_not_the_file() {
        for answer in [
            "HTTP/1.1 302 Found\r\nlocation: http://127.0.0.1:1/\r\ncontent-length: 0\r\n\r\n",
            "HTTP/1.1 403 Forbidden\r\ncontent-length: 4\r\n\r\nfile",
            "HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nfiles",
            "HTTP/1.1 200 OK\r\ncontent-length: 3\r\n\r\nfil",
        ] {
            let (link, _asked) = store(answer).await;
            let read = HttpLinkedBlobReader::new().unwrap().read(&link, 4).await;
            match read {
                Err(LinkFailure::NotTheFile(why)) => assert!(!why.contains("secret"), "{why}"),
                other => panic!("{answer:?} was read as {other:?}"),
            }
        }
    }

    #[test]
    fn only_an_https_link_to_a_named_host_is_admitted() {
        let reader = Arc::new(HttpLinkedBlobReader::new().unwrap());
        let links = TreeLinks::new(&["store.example.com".to_string()], reader).unwrap();
        assert!(links
            .admitted("https://store.example.com/blob?sig=s")
            .is_some());
        for link in [
            "http://store.example.com/blob",
            "https://other.example.com/blob",
            "https://store.example.com.other.net/blob",
            "https://store.example.com:8443/blob",
            "https://person@store.example.com/blob",
            "/blob",
        ] {
            assert!(links.admitted(link).is_none(), "{link}");
        }
    }

    #[test]
    fn a_configured_host_is_a_host_name() {
        for host in ["https://store.example.com", "store.example.com/x", ""] {
            let reader = Arc::new(HttpLinkedBlobReader::new().unwrap());
            assert!(
                TreeLinks::new(&[host.to_string()], reader).is_err(),
                "{host}"
            );
        }
    }
}
