// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A service on a socket file
//!
//! The orchestrator and its host's FUSE daemon call each other on one host
//! (AEGIS ADR-107). On a socket file the file system says who may call: the
//! directory the file lies in, which only their two users may enter. The file
//! itself is open to all who can reach it, since the two users differ.
//!
//! The directory is what a container is given, never the file: a file bound
//! into a container stays the one of a server that is gone.
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure Layer
//! - **Purpose:** Listener for gRPC services on a socket file

use std::io::{Error, ErrorKind, Result};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::Path;

use tokio::net::UnixListener;
use tokio_stream::wrappers::UnixListenerStream;

/// Listen on the socket file `path`, in the place of one an earlier process
/// left. Refused when every user of the host may enter the file's directory,
/// and when `path` is anything but a socket.
pub fn listen(path: &Path) -> Result<UnixListenerStream> {
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "the path names no directory"))?;
    if std::fs::metadata(directory)?.permissions().mode() & 0o007 != 0 {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            format!("{} is open to every user of the host", directory.display()),
        ));
    }
    match std::fs::symlink_metadata(path) {
        Ok(found) if found.file_type().is_socket() => std::fs::remove_file(path)?,
        Ok(_) => {
            return Err(Error::new(
                ErrorKind::AlreadyExists,
                format!("{} is there and is no socket", path.display()),
            ))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666))?;
    Ok(UnixListenerStream::new(listener))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory of its owner alone. `tempfile::tempdir` makes one that
    /// every user of the host may enter, under the usual umask.
    fn private_directory() -> tempfile::TempDir {
        tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap()
    }

    fn refusal(path: &Path) -> Option<ErrorKind> {
        listen(path).err().map(|e| e.kind())
    }

    #[tokio::test]
    async fn a_socket_left_behind_is_replaced() {
        let directory = private_directory();
        let path = directory.path().join("core.sock");
        drop(listen(&path).unwrap());
        assert!(path.exists(), "a listener leaves its file behind");
        assert_eq!(refusal(&path), None);
    }

    #[tokio::test]
    async fn another_file_is_not_removed() {
        let directory = private_directory();
        let path = directory.path().join("notes");
        std::fs::write(&path, "kept").unwrap();
        assert_eq!(refusal(&path), Some(ErrorKind::AlreadyExists));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "kept");
    }

    #[tokio::test]
    async fn a_directory_every_user_may_enter_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let open = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(directory.path(), open).unwrap();
        let path = directory.path().join("core.sock");
        assert_eq!(refusal(&path), Some(ErrorKind::PermissionDenied));
        assert!(!path.exists());
    }
}
