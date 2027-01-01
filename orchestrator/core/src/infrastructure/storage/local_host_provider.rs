// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Local Host Storage Provider
//!
//! Provides direct access to local host paths on the orchestrator via std::fs.
//! Uses PathSanitizer within AegisFSAL to restrict agents to their assigned
//! volume roots, per ADR-047.
//!
//! Each name of a path is opened in the directory opened before it, and no
//! link is followed: a link is an entry of its own, which is listed, moved and
//! deleted, and any other operation at it or through it is refused. Only the
//! storage root and the volumes' root under it, which the node's owner places,
//! may be links. No link is moved into a repository's `.git`: git in this
//! process opens the parts of one by their paths.
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure Layer
//! - **Purpose:** Implements internal responsibilities for local_host

use crate::domain::storage::{
    volume_file_mode, DirEntry, FileAttributes, FileHandle, FileType, OpenMode, StorageError,
    StorageProvider,
};
use async_trait::async_trait;
use std::ffi::OsString;
use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

/// Held for each move, by every provider of this process: what a move looked
/// at is then what it moves, and its place is still where its path says.
static MOVES: Mutex<()> = Mutex::new(());

/// The volumes' root under the storage root.
const VOLUMES_ROOT: [&str; 2] = ["aegis", "volumes"];

/// An open directory. A name in it is reached through the open directory
/// itself, so what its path leads to meanwhile does not matter. Only Linux
/// gives an open directory a path; elsewhere the path it was opened at is used.
struct Folder {
    #[cfg(target_os = "linux")]
    dir: File,
    #[cfg(not(target_os = "linux"))]
    path: PathBuf,
}

impl Folder {
    /// Open the directory at `path`; one that is a link only when `follow`.
    fn open(path: &Path, follow: bool) -> io::Result<Self> {
        #[cfg(target_os = "linux")]
        let flags = libc::O_DIRECTORY | libc::O_PATH;
        #[cfg(not(target_os = "linux"))]
        let flags = libc::O_DIRECTORY;
        let flags = if follow {
            flags
        } else {
            flags | libc::O_NOFOLLOW
        };
        let opened = File::options().read(true).custom_flags(flags).open(path);
        let dir = opened.map_err(|e| {
            // A link that is not followed is answered as "not a directory".
            if !follow && path.is_symlink() {
                io::Error::from_raw_os_error(libc::ELOOP)
            } else {
                e
            }
        })?;
        #[cfg(not(target_os = "linux"))]
        drop(dir);
        Ok(Self {
            #[cfg(target_os = "linux")]
            dir,
            #[cfg(not(target_os = "linux"))]
            path: path.to_path_buf(),
        })
    }

    /// The path of `name` in this directory, good while the directory is held.
    fn at(&self, name: impl AsRef<Path>) -> PathBuf {
        #[cfg(target_os = "linux")]
        let path = {
            use std::os::fd::AsRawFd;
            PathBuf::from(format!("/proc/self/fd/{}", self.dir.as_raw_fd()))
        };
        #[cfg(not(target_os = "linux"))]
        let path = &self.path;
        path.join(name)
    }
}

/// Where an entry is: its path in its directory, which is held open with it.
/// The entry itself may be a link.
struct Place {
    path: PathBuf,
    _folder: Folder,
}

/// The answer for `e`, a failure at `path`: one that met a link is an invalid
/// path, any other is `other`'s.
fn failed(path: &str, e: io::Error, other: impl FnOnce(String) -> StorageError) -> StorageError {
    if e.raw_os_error() == Some(libc::ELOOP) {
        return StorageError::InvalidPath(format!("{} leads through a link", path.escape_debug()));
    }
    other(e.to_string())
}

/// Whether `path` is a link or a folder with one in it, at any depth; not when
/// there is nothing at it.
pub(crate) fn holds_link(path: &Path) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(meta) if meta.is_symlink() => return Ok(true),
        Ok(meta) if meta.is_dir() => {}
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => return Ok(false),
    }
    for entry in std::fs::read_dir(path)? {
        if holds_link(&entry?.path())? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The bytes of everything in `top`, at any depth. A link counts as the entry
/// it is, as `stat` reports it, and is not followed. What goes while `top` is
/// read is not counted; anything else that cannot be read is an error.
fn bytes_in(top: &Folder) -> io::Result<u64> {
    let mut total: u64 = 0;
    // Each folder by its names from `top`, opened when its turn comes: no more
    // than two are open at a time, however many there are.
    let mut pending: Vec<Vec<OsString>> = vec![Vec::new()];
    while let Some(names) = pending.pop() {
        let entries = match entries_below(top, &names) {
            Err(e) if e.kind() == io::ErrorKind::NotFound && !names.is_empty() => continue,
            entries => entries?,
        };
        for entry in entries {
            let entry = entry?;
            let metadata = match entry.metadata() {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                metadata => metadata?,
            };
            if metadata.is_dir() {
                let mut below = names.clone();
                below.push(entry.file_name());
                pending.push(below);
            } else {
                total = total.saturating_add(metadata.len());
            }
        }
    }
    Ok(total)
}

/// The entries of the directory `names` lead to from `top`, none of them
/// through a link.
fn entries_below(top: &Folder, names: &[OsString]) -> io::Result<std::fs::ReadDir> {
    let mut below: Option<Folder> = None;
    for name in names {
        let at = below.as_ref().unwrap_or(top).at(name);
        below = Some(Folder::open(&at, false)?);
    }
    std::fs::read_dir(below.as_ref().unwrap_or(top).at("."))
}

/// Whether `names` lead to a `.git` or into one, in any case of the letters,
/// since a host may not tell them apart.
fn in_a_repository(names: &[OsString]) -> bool {
    names.iter().any(|name| name.eq_ignore_ascii_case(".git"))
}

/// The path a handle holds.
fn path_of(handle: &FileHandle) -> Result<String, StorageError> {
    String::from_utf8(handle.0.clone())
        .map_err(|_| StorageError::InvalidPath("Invalid handle".into()))
}

pub struct LocalHostStorageProvider {
    /// The root path on the local host to mount
    mount_point: PathBuf,
    /// The id on record for the volumes' root under the mount point, held by
    /// the node's default storage alone (ADR-047, Update of 2026-12-31).
    /// With it, things are made and removed under that root only while the
    /// root holds this id.
    volumes_root_id: Option<uuid::Uuid>,
}

impl LocalHostStorageProvider {
    pub fn new(mount_point: impl Into<PathBuf>) -> Result<Self, StorageError> {
        let path = mount_point.into();
        if !path.exists() {
            std::fs::create_dir_all(&path).map_err(|e| {
                StorageError::IoError(format!(
                    "Failed to create mount point {}: {}",
                    path.display(),
                    e
                ))
            })?;
        }
        Ok(Self {
            mount_point: path,
            volumes_root_id: None,
        })
    }

    /// The node's default storage over `mount_point`, whose volumes' root is
    /// known by `root_id` (ADR-047, Update of 2026-12-31). It makes neither
    /// the mount point nor the root: [`super::root_mark::take_root`] does.
    pub fn with_volumes_root_id(mount_point: impl Into<PathBuf>, root_id: uuid::Uuid) -> Self {
        Self {
            mount_point: mount_point.into(),
            volumes_root_id: Some(root_id),
        }
    }

    /// Refuse a call that makes or removes what `names` lead to, or answers
    /// it as not there, when it lies under the volumes' root and that root
    /// does not hold the id on record. A provider with no id on record
    /// refuses nothing here.
    fn check_volumes_root(&self, names: &[OsString]) -> Result<(), StorageError> {
        let Some(on_record) = self.volumes_root_id else {
            return Ok(());
        };
        let under_the_root = names.len() >= VOLUMES_ROOT.len()
            && names
                .iter()
                .zip(VOLUMES_ROOT)
                .all(|(name, root)| name == root);
        if !under_the_root {
            return Ok(());
        }
        match super::root_mark::read_root_id(&self.mount_point) {
            Ok(Some(found)) if found == on_record => Ok(()),
            _ => Err(StorageError::IoError(super::root_mark::refusal(
                &self.mount_point,
            ))),
        }
    }

    /// The host path of `path` under the mount point: refused when `path` is
    /// not plain names (a dot segment in any spelling, a backslash, a control
    /// character) or, joined, does not lie under the mount point (ITEM-1516).
    fn resolve_path(&self, path: &str) -> Result<PathBuf, StorageError> {
        crate::domain::storage::check_plain_storage_path(path)?;
        let relative = path.strip_prefix('/').unwrap_or(path);
        let resolved = self.mount_point.join(relative);
        if !resolved.starts_with(&self.mount_point) {
            return Err(StorageError::InvalidPath(format!(
                "{} is outside the mount point",
                path.escape_debug()
            )));
        }
        Ok(resolved)
    }

    /// The names that lead from the mount point to `path`, none for the mount
    /// point itself; refused as [`Self::resolve_path`] refuses.
    fn names(&self, path: &str) -> Result<Vec<OsString>, StorageError> {
        let resolved = self.resolve_path(path)?;
        let below = resolved.strip_prefix(&self.mount_point).map_err(|_| {
            StorageError::InvalidPath(format!(
                "{} is outside the mount point",
                path.escape_debug()
            ))
        })?;
        Ok(below.iter().map(OsString::from).collect())
    }

    /// Open the directory `names` leads to, one name after the other, and make
    /// each that is missing when `make` says so.
    fn folder(&self, names: &[OsString], make: bool) -> io::Result<Folder> {
        if make && !self.mount_point.exists() {
            std::fs::create_dir_all(&self.mount_point)?;
        }
        let mut folder = Folder::open(&self.mount_point, true)?;
        for (depth, name) in names.iter().enumerate() {
            let follow = depth < VOLUMES_ROOT.len()
                && names[..=depth]
                    .iter()
                    .zip(VOLUMES_ROOT)
                    .all(|(name, root)| name == root);
            let at = folder.at(name);
            let opened = match Folder::open(&at, follow) {
                Err(e) if make && e.kind() == io::ErrorKind::NotFound => {
                    match std::fs::create_dir(&at) {
                        // Another call may have made it meanwhile.
                        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
                        _ => Folder::open(&at, follow),
                    }
                }
                opened => opened,
            };
            folder = opened?;
        }
        Ok(folder)
    }

    /// Where the entry `names` leads to is, whether or not it is there; its
    /// directories are made when `make` says so.
    fn place(&self, names: &[OsString], make: bool) -> io::Result<Place> {
        let (folder, name) = match names.split_last() {
            Some((name, parents)) => (self.folder(parents, make)?, name.clone()),
            None => (self.folder(&[], make)?, OsString::from(".")),
        };
        Ok(Place {
            path: folder.at(name),
            _folder: folder,
        })
    }

    /// Open the file `names` leads to with `options`.
    fn open(&self, names: &[OsString], options: &mut OpenOptions) -> io::Result<File> {
        let place = self.place(names, false)?;
        options.custom_flags(libc::O_NOFOLLOW).open(&place.path)
    }
}

#[async_trait]
impl StorageProvider for LocalHostStorageProvider {
    async fn create_directory(&self, path: &str) -> Result<(), StorageError> {
        let names = self.names(path)?;
        self.check_volumes_root(&names)?;
        self.place(&names, true)
            .and_then(|place| std::fs::create_dir(&place.path))
            .map_err(|e| match e.kind() {
                io::ErrorKind::AlreadyExists => StorageError::AlreadyExists(path.to_string()),
                _ => failed(path, e, |e| {
                    StorageError::IoError(format!("Create dir failed: {e}"))
                }),
            })
    }

    async fn delete_directory(&self, path: &str) -> Result<(), StorageError> {
        let fs_path = self.resolve_path(path)?;
        // `/` and an empty path name the root itself, which holds every
        // volume: it is not a directory to delete.
        if fs_path == self.mount_point {
            return Err(StorageError::InvalidPath(
                "The storage root is not deleted".to_string(),
            ));
        }
        let not_deleted = |e: io::Error| {
            failed(path, e, |e| {
                StorageError::IoError(format!("Delete dir failed: {e}"))
            })
        };
        let names = self.names(path)?;
        self.check_volumes_root(&names)?;
        let place = self.place(&names, false).and_then(|place| {
            place.path.symlink_metadata()?;
            Ok(place)
        });
        if matches!(&place, Err(e) if e.kind() == io::ErrorKind::NotFound) {
            let volumes = self.mount_point.join("aegis/volumes");
            let root = if fs_path.starts_with(&volumes) {
                &volumes
            } else {
                &self.mount_point
            };
            if !root.try_exists().map_err(not_deleted)? {
                return Err(StorageError::IoError(format!(
                    "Delete dir failed: the storage root {} is not there",
                    root.display()
                )));
            }
            return Err(StorageError::NotFound(path.to_string()));
        }
        // A link in the directory, or in its place, is removed itself.
        place
            .and_then(|place| std::fs::remove_dir_all(&place.path))
            .map_err(not_deleted)
    }

    /// The host's own `rmdir`, which refuses a directory that holds anything.
    async fn delete_empty_directory(&self, path: &str) -> Result<(), StorageError> {
        let names = self.names(path)?;
        if names.is_empty() {
            return Err(StorageError::InvalidPath(
                "The storage root is not deleted".to_string(),
            ));
        }
        self.check_volumes_root(&names)?;
        self.place(&names, false)
            .and_then(|place| std::fs::remove_dir(&place.path))
            .map_err(|e| match e.raw_os_error() {
                // POSIX lets `rmdir` answer either for a directory in use.
                Some(libc::ENOTEMPTY | libc::EEXIST) => StorageError::NotEmpty(path.to_string()),
                Some(libc::ENOENT) => StorageError::NotFound(path.to_string()),
                _ => failed(path, e, |e| {
                    StorageError::IoError(format!("Delete dir failed: {e}"))
                }),
            })
    }

    async fn set_quota(&self, _path: &str, _bytes: u64) -> Result<(), StorageError> {
        // Handled by AegisFSAL
        Ok(())
    }

    /// The sizes of everything in the directory, read from the host. One that
    /// is not there holds nothing, as long as the storage root is the one it
    /// would lie under: a file's first write makes its directories.
    async fn get_usage(&self, path: &str) -> Result<u64, StorageError> {
        let names = self.names(path)?;
        let folder = match self.folder(&names, false) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.check_volumes_root(&names)
                    .map_err(|e| StorageError::UsageUnreadable(e.to_string()))?;
                if !self.mount_point.is_dir() {
                    return Err(StorageError::UsageUnreadable(format!(
                        "the storage root {} is not there",
                        self.mount_point.display()
                    )));
                }
                return Ok(0);
            }
            folder => folder.map_err(|e| failed(path, e, StorageError::UsageUnreadable))?,
        };
        // A large directory takes a while to read.
        tokio::task::spawn_blocking(move || bytes_in(&folder))
            .await
            .map_err(|e| StorageError::UsageUnreadable(e.to_string()))?
            .map_err(|e| StorageError::UsageUnreadable(e.to_string()))
    }

    async fn health_check(&self) -> Result<(), StorageError> {
        if self.mount_point.exists() {
            Ok(())
        } else {
            Err(StorageError::IoError("Mount point missing".to_string()))
        }
    }

    // --- POSIX File Operations (ADR-036) ---

    async fn open_file(&self, path: &str, mode: OpenMode) -> Result<FileHandle, StorageError> {
        let names = self.names(path)?;
        let not_there = |e: io::Error| {
            failed(path, e, |e| {
                StorageError::FileNotFound(format!("{path}: {e}"))
            })
        };
        match mode {
            OpenMode::ReadOnly => {
                let metadata = self
                    .place(&names, false)
                    .and_then(|place| place.path.symlink_metadata())
                    .map_err(not_there)?;
                if metadata.is_symlink() {
                    return Err(not_there(io::Error::from_raw_os_error(libc::ELOOP)));
                }
                if metadata.is_dir() {
                    return Err(StorageError::IsDirectory(path.to_string()));
                }
            }
            OpenMode::WriteOnly => {
                self.open(&names, File::options().write(true))
                    .map_err(not_there)?;
            }
            OpenMode::ReadWrite => {
                self.open(&names, File::options().read(true).write(true))
                    .map_err(not_there)?;
            }
            OpenMode::Create => {
                self.check_volumes_root(&names)?;
                self.open(
                    &names,
                    File::options().write(true).create(true).truncate(true),
                )
                .map_err(|e| {
                    failed(path, e, |e| {
                        StorageError::IoError(format!("Create failed {path}: {e}"))
                    })
                })?;
            }
        };

        Ok(FileHandle(path.as_bytes().to_vec()))
    }

    async fn read_at(
        &self,
        handle: &FileHandle,
        offset: u64,
        length: usize,
    ) -> Result<Vec<u8>, StorageError> {
        let path = path_of(handle)?;
        let mut file = self
            .open(&self.names(&path)?, File::options().read(true))
            .map_err(|e| failed(&path, e, StorageError::FileNotFound))?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| StorageError::IoError(e.to_string()))?;

        let mut buffer = vec![0u8; length];
        let bytes_read = file
            .read(&mut buffer)
            .map_err(|e| StorageError::IoError(e.to_string()))?;
        buffer.truncate(bytes_read);
        Ok(buffer)
    }

    async fn write_at(
        &self,
        handle: &FileHandle,
        offset: u64,
        data: &[u8],
    ) -> Result<usize, StorageError> {
        let path = path_of(handle)?;
        let mut file = self
            .open(&self.names(&path)?, File::options().write(true))
            .map_err(|e| failed(&path, e, StorageError::FileNotFound))?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| StorageError::IoError(e.to_string()))?;
        file.write_all(data)
            .map_err(|e| StorageError::IoError(e.to_string()))?;
        Ok(data.len())
    }

    async fn close_file(&self, _handle: &FileHandle) -> Result<(), StorageError> {
        Ok(())
    }

    async fn stat(&self, path: &str) -> Result<FileAttributes, StorageError> {
        let metadata = self
            .place(&self.names(path)?, false)
            .and_then(|place| place.path.symlink_metadata())
            .map_err(|e| failed(path, e, StorageError::FileNotFound))?;
        let file_type = file_type_of(&metadata);

        // A file's mode is one of git's two and a directory's 0755, whatever
        // the host holds (ADR-036 Update `file-modes-2026-12-22`, M3).
        let mode = match file_type {
            FileType::Directory => 0o755,
            _ => volume_file_mode(metadata.mode()),
        };

        let mtime = metadata
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        Ok(FileAttributes {
            file_type,
            size: metadata.len(),
            mtime,
            atime: mtime,
            ctime: mtime,
            mode,
            uid: metadata.uid(),
            gid: metadata.gid(),
            nlink: metadata.nlink() as u32,
        })
    }

    async fn readdir(&self, path: &str) -> Result<Vec<DirEntry>, StorageError> {
        let mut entries = Vec::new();

        let read_dir = self
            .folder(&self.names(path)?, false)
            .and_then(|folder| std::fs::read_dir(folder.at(".")))
            .map_err(|e| match e.kind() {
                io::ErrorKind::NotFound => StorageError::NotFound(path.to_string()),
                _ => failed(path, e, |_| StorageError::IoError("readdir failed".into())),
            })?;
        for entry in read_dir {
            let entry = entry.map_err(|_| StorageError::IoError("entry read failed".into()))?;
            let metadata = entry
                .metadata()
                .map_err(|_| StorageError::IoError("meta failed".into()))?;
            entries.push(DirEntry {
                name: entry.file_name().to_string_lossy().to_string(),
                file_type: file_type_of(&metadata),
            });
        }
        Ok(entries)
    }

    async fn create_file(&self, path: &str, mode: u32) -> Result<FileHandle, StorageError> {
        let names = self.names(path)?;
        self.check_volumes_root(&names)?;
        self.place(&names, true)
            .and_then(|place| {
                let file = File::options()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&place.path)?;
                // The file keeps the mode it is created with, as one of git's
                // two, whatever the host's umask (ADR-036 Update
                // `file-modes-2026-12-22`).
                file.set_permissions(Permissions::from_mode(volume_file_mode(mode)))
            })
            .map_err(|e| failed(path, e, StorageError::IoError))?;
        Ok(FileHandle(path.as_bytes().to_vec()))
    }

    /// Written beside its place under a name of its own and moved there once
    /// it is whole.
    async fn write_new_file(
        &self,
        path: &str,
        mode: u32,
        bytes: bytes::Bytes,
    ) -> Result<(), StorageError> {
        let names = self.names(path)?;
        let Some((name, parents)) = names.split_last() else {
            return Err(StorageError::InvalidPath(path.to_string()));
        };
        self.check_volumes_root(&names)?;
        let folder = self
            .folder(parents, true)
            .map_err(|e| failed(path, e, StorageError::IoError))?;
        let part = folder.at(format!(".{}.part", uuid::Uuid::new_v4()));
        let write = || -> io::Result<()> {
            let mut file = File::options().write(true).create_new(true).open(&part)?;
            file.write_all(&bytes)?;
            // The mode as `create_file` keeps it.
            file.set_permissions(Permissions::from_mode(volume_file_mode(mode)))?;
            std::fs::rename(&part, folder.at(name))
        };
        write().map_err(|e| {
            let _ = std::fs::remove_file(&part);
            StorageError::IoError(e.to_string())
        })
    }

    async fn delete_file(&self, path: &str) -> Result<(), StorageError> {
        let names = self.names(path)?;
        self.check_volumes_root(&names)?;
        self.place(&names, false)
            .and_then(|place| std::fs::remove_file(&place.path))
            .map_err(|e| failed(path, e, StorageError::IoError))
    }

    /// A link, or a folder that holds one, is not moved to a `.git` or into
    /// one.
    async fn rename(&self, from: &str, to: &str) -> Result<(), StorageError> {
        let (from_names, to_names) = (self.names(from)?, self.names(to)?);
        self.check_volumes_root(&from_names)?;
        self.check_volumes_root(&to_names)?;
        let _moves = MOVES.lock().unwrap_or_else(PoisonError::into_inner);
        let not_moved = |e| failed(from, e, StorageError::IoError);
        let source = self.place(&from_names, false).map_err(not_moved)?;
        if in_a_repository(&to_names) && holds_link(&source.path).map_err(not_moved)? {
            return Err(StorageError::InvalidPath(format!(
                "{} is or holds a link, and a repository's folder takes none",
                from.escape_debug()
            )));
        }
        self.place(&to_names, false)
            .and_then(|target| std::fs::rename(&source.path, &target.path))
            .map_err(|e| failed(to, e, StorageError::IoError))
    }

    async fn truncate(&self, path: &str, size: u64) -> Result<(), StorageError> {
        let file = self
            .open(&self.names(path)?, File::options().write(true))
            .map_err(|e| failed(path, e, StorageError::FileNotFound))?;
        file.set_len(size)
            .map_err(|e| StorageError::IoError(e.to_string()))
    }

    async fn set_mode(&self, path: &str, mode: u32) -> Result<(), StorageError> {
        let not_there = |e| failed(path, e, StorageError::FileNotFound);
        let file = self
            .open(&self.names(path)?, File::options().read(true))
            .map_err(not_there)?;
        if file.metadata().map_err(not_there)?.is_dir() {
            return Err(StorageError::IsDirectory(path.to_string()));
        }
        // The file keeps its new mode as one of git's two (ADR-036 Update
        // `file-modes-2026-12-22`, M5).
        file.set_permissions(Permissions::from_mode(volume_file_mode(mode)))
            .map_err(|e| StorageError::IoError(e.to_string()))
    }

    /// Refused, as every other call is, when a link is on the way.
    async fn host_folder(&self, path: &str) -> Result<PathBuf, StorageError> {
        self.folder(&self.names(path)?, false)
            .map_err(|e| match e.kind() {
                io::ErrorKind::NotFound => StorageError::NotFound(path.to_string()),
                _ => failed(path, e, StorageError::IoError),
            })?;
        self.resolve_path(path)
    }
}

/// The kind of the entry `metadata` was read of, a link's own when it is one.
fn file_type_of(metadata: &std::fs::Metadata) -> FileType {
    if metadata.is_symlink() {
        FileType::Symlink
    } else if metadata.is_dir() {
        FileType::Directory
    } else {
        FileType::File
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `truncate` cuts a file below its length and extends it with zero
    /// bytes beyond it, as an `O_TRUNC` open or `truncate(2)` through a
    /// mount of a host-path volume asks.
    #[tokio::test]
    async fn truncate_cuts_and_extends_a_file_on_the_host() {
        let root = tempfile::tempdir().expect("scratch root");
        std::fs::write(root.path().join("f"), b"0123456789").expect("fixture");
        let provider = LocalHostStorageProvider::new(root.path()).expect("provider");

        provider.truncate("/f", 3).await.expect("truncate to 3");
        assert_eq!(std::fs::read(root.path().join("f")).unwrap(), b"012");

        provider.truncate("/f", 5).await.expect("truncate to 5");
        assert_eq!(std::fs::read(root.path().join("f")).unwrap(), b"012\0\0");
    }

    /// ITEM-733: a directory's usage is the bytes of every file in it, at any
    /// depth, and of nothing beside it. One that is not there holds nothing.
    #[tokio::test]
    async fn usage_is_the_bytes_of_every_file_in_the_directory() {
        let scratch = tempfile::tempdir().expect("scratch root");
        let provider = LocalHostStorageProvider::new(scratch.path()).expect("provider");
        let tenant = scratch.path().join("aegis/volumes/t");
        std::fs::create_dir_all(tenant.join("v/a/b")).expect("fixture");
        std::fs::create_dir_all(tenant.join("v/empty")).expect("fixture");
        std::fs::create_dir_all(tenant.join("v2")).expect("fixture");
        std::fs::write(tenant.join("v/top.bin"), [7u8; 300]).expect("fixture");
        std::fs::write(tenant.join("v/a/.hidden"), [7u8; 40]).expect("fixture");
        std::fs::write(tenant.join("v/a/b/deep"), [7u8; 5]).expect("fixture");
        std::fs::write(tenant.join("v2/other"), [7u8; 1000]).expect("fixture");

        for path in ["/aegis/volumes/t/v", "/aegis/volumes/t/v/"] {
            assert_eq!(provider.get_usage(path).await, Ok(345), "{path}");
        }
        assert_eq!(provider.get_usage("/aegis/volumes/t/v/empty").await, Ok(0));
        assert_eq!(provider.get_usage("/aegis/volumes/t/none").await, Ok(0));
    }

    /// ITEM-733: a link counts as the entry it is, never as what it leads to,
    /// and a directory behind one is not measured.
    #[tokio::test]
    async fn usage_does_not_follow_a_link() {
        let (scratch, provider) = a_volume_with_links();
        let beside = scratch.path().join("beside");
        std::fs::write(beside.join("large"), vec![7u8; 100_000]).expect("fixture");
        let volume = scratch.path().join("root/aegis/volumes/t/v");
        std::fs::write(volume.join("own"), b"own").expect("fixture");
        let links: u64 = ["folder", "file", "gone"]
            .iter()
            .map(|name| volume.join(name).symlink_metadata().unwrap().len())
            .sum();

        let usage = provider.get_usage("/aegis/volumes/t/v").await;
        assert_eq!(usage, Ok(3 + links));
        let behind = provider.get_usage("/aegis/volumes/t/v/folder").await;
        assert!(
            matches!(behind, Err(StorageError::InvalidPath(_))),
            "{behind:?}"
        );
    }

    /// ITEM-733: while the storage root is away, or another stands in its
    /// place, a directory that is not found is not measured as empty.
    #[tokio::test]
    async fn usage_without_the_storage_root_is_an_error() {
        use crate::infrastructure::storage::root_mark::take_root;

        let scratch = tempfile::tempdir().expect("scratch");
        let root = scratch.path().join("root");
        let provider = LocalHostStorageProvider::new(&root).expect("provider");
        std::fs::remove_dir(&root).expect("the root goes");
        let usage = provider.get_usage("/aegis/volumes/t/v").await;
        assert!(
            matches!(usage, Err(StorageError::UsageUnreadable(_))),
            "no root: {usage:?}"
        );

        let marked = scratch.path().join("marked");
        std::fs::create_dir(&marked).expect("fixture");
        let root_id = take_root(&marked).expect("the root is taken");
        let provider = LocalHostStorageProvider::with_volumes_root_id(&marked, root_id);
        assert_eq!(provider.get_usage("/aegis/volumes/t/v").await, Ok(0));
        std::fs::write(
            marked.join("aegis/volumes/.aegis-root-id"),
            uuid::Uuid::new_v4().to_string(),
        )
        .expect("another root");
        let usage = provider.get_usage("/aegis/volumes/t/v").await;
        assert!(
            matches!(usage, Err(StorageError::UsageUnreadable(_))),
            "another root: {usage:?}"
        );
    }

    /// `delete_directory` answers `NotFound` for a directory that is not
    /// under the volumes' root, and an I/O error while there is no root.
    #[tokio::test]
    async fn delete_directory_answers_by_the_volumes_root() {
        let scratch = tempfile::tempdir().expect("scratch root");
        let provider = LocalHostStorageProvider::new(scratch.path()).expect("provider");
        let path = "/aegis/volumes/tenant/volume";
        provider.create_directory(path).await.expect("create");
        let (root, away) = (scratch.path().join("aegis"), scratch.path().join("away"));

        std::fs::rename(&root, &away).unwrap();
        let answer = provider.delete_directory(path).await;
        assert!(
            matches!(answer, Err(StorageError::IoError(_))),
            "without the root: {answer:?}"
        );

        std::fs::rename(&away, &root).unwrap();
        provider.delete_directory(path).await.expect("delete");
        let answer = provider.delete_directory(path).await;
        assert!(
            matches!(answer, Err(StorageError::NotFound(_))),
            "once it is deleted: {answer:?}"
        );
    }

    /// The provider's own root is not a directory to delete: `/` and an
    /// empty path are refused, and what lies under the root stays
    /// (aegis-architecture ITEM-623).
    #[tokio::test]
    async fn delete_directory_of_the_root_is_refused() {
        let scratch = tempfile::tempdir().expect("scratch root");
        let provider = LocalHostStorageProvider::new(scratch.path()).expect("provider");
        let volume = scratch.path().join("aegis/volumes/tenant/volume");
        std::fs::create_dir_all(&volume).expect("fixture");
        std::fs::write(scratch.path().join("kept.txt"), b"kept").expect("fixture");

        for path in ["/", ""] {
            let answer = provider.delete_directory(path).await;
            assert!(
                matches!(answer, Err(StorageError::InvalidPath(_))),
                "delete of {path:?}: {answer:?}"
            );
        }
        assert!(
            scratch.path().join("kept.txt").exists(),
            "a file under the root was removed"
        );
        assert!(volume.is_dir(), "a directory under the root was removed");
    }

    /// ITEM-646: a folder that holds anything is refused and keeps it; an
    /// empty one goes. The root is refused, and a missing folder is missing.
    #[tokio::test]
    async fn delete_empty_directory_takes_only_an_empty_one() {
        let scratch = tempfile::tempdir().expect("scratch root");
        let provider = LocalHostStorageProvider::new(scratch.path()).expect("provider");
        let folder = scratch.path().join("v/d");
        std::fs::create_dir_all(&folder).expect("fixture");
        std::fs::write(folder.join("kept.txt"), b"kept").expect("fixture");

        for path in ["/v/d", "/v"] {
            let answer = provider.delete_empty_directory(path).await;
            assert!(
                matches!(answer, Err(StorageError::NotEmpty(_))),
                "{path}: {answer:?}"
            );
        }
        assert_eq!(std::fs::read(folder.join("kept.txt")).unwrap(), b"kept");

        std::fs::remove_file(folder.join("kept.txt")).unwrap();
        provider
            .delete_empty_directory("/v/d")
            .await
            .expect("an empty folder");
        assert!(!folder.exists());
        let answer = provider.delete_empty_directory("/v/d").await;
        assert!(
            matches!(answer, Err(StorageError::NotFound(_))),
            "once it is gone: {answer:?}"
        );
        let answer = provider.delete_empty_directory("/").await;
        assert!(
            matches!(answer, Err(StorageError::InvalidPath(_))),
            "the root: {answer:?}"
        );
    }

    /// ADR-047, Update of 2026-12-31: the node's default storage makes and
    /// removes nothing under its volumes' root while that root does not hold
    /// the id on record, and it makes no root. Each such call is refused
    /// with the command that takes a root as it is. Outside the volumes'
    /// root it is not held to the id.
    #[tokio::test]
    async fn under_a_root_without_its_id_no_call_makes_or_removes() {
        use crate::infrastructure::storage::root_mark::{take_root, TAKE_ROOT_COMMAND};

        let scratch = tempfile::tempdir().expect("scratch root");
        let root_id = take_root(scratch.path()).expect("the root is taken");
        let provider = LocalHostStorageProvider::with_volumes_root_id(scratch.path(), root_id);
        let volume = "/aegis/volumes/tenant/volume";
        let kept = format!("{volume}/kept.txt");
        let moved = format!("{volume}/moved.txt");
        provider.create_directory(volume).await.expect("create");
        provider.create_file(&kept, 0o644).await.expect("a file");
        provider.create_file(&moved, 0o644).await.expect("a file");

        // Another root stands in its place, with the same names and an id of
        // its own.
        let (root, away) = (scratch.path().join("aegis"), scratch.path().join("away"));
        std::fs::rename(&root, &away).unwrap();
        let other = root.join("volumes/tenant/volume");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(
            root.join("volumes/.aegis-root-id"),
            uuid::Uuid::new_v4().to_string(),
        )
        .unwrap();
        std::fs::write(other.join("kept.txt"), b"other").unwrap();
        std::fs::write(other.join("moved.txt"), b"other").unwrap();

        let refused = [
            provider
                .create_directory(&format!("{volume}/dir"))
                .await
                .err(),
            provider
                .create_file(&format!("{volume}/new.txt"), 0o644)
                .await
                .err(),
            provider
                .write_new_file(
                    &format!("{volume}/whole.txt"),
                    0o644,
                    bytes::Bytes::from_static(b"new"),
                )
                .await
                .err(),
            provider
                .open_file(&format!("{volume}/opened.txt"), OpenMode::Create)
                .await
                .err(),
            provider.delete_file(&kept).await.err(),
            provider
                .rename(&moved, &format!("{volume}/there.txt"))
                .await
                .err(),
            provider.delete_directory(volume).await.err(),
        ];
        for (call, answer) in refused.iter().enumerate() {
            assert!(
                matches!(answer, Some(StorageError::IoError(said)) if said.contains(TAKE_ROOT_COMMAND)),
                "call {call}: {answer:?}"
            );
        }
        let mut left: Vec<String> = std::fs::read_dir(&other)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["kept.txt", "moved.txt"]);

        // No root at all: none is made, and a file beside the volumes' root
        // is still written.
        std::fs::remove_dir_all(&root).unwrap();
        provider
            .create_file(&format!("{volume}/new.txt"), 0o644)
            .await
            .expect_err("a file was made without the root");
        provider
            .write_new_file(
                &format!("{volume}/whole.txt"),
                0o644,
                bytes::Bytes::from_static(b"new"),
            )
            .await
            .expect_err("a file was written without the root");
        assert!(!root.exists(), "the root was made again");
        provider
            .create_file("/beside.txt", 0o644)
            .await
            .expect("a file outside the volumes' root");

        // The root is back: the same calls are answered.
        std::fs::rename(&away, &root).unwrap();
        provider.delete_file(&kept).await.expect("delete a file");
        provider
            .rename(&moved, &format!("{volume}/there.txt"))
            .await
            .expect("rename");
        provider.delete_directory(volume).await.expect("delete");
    }

    /// ADR-047, Update of 2026-12-31: an empty directory under a root that
    /// does not hold the id on record is not removed, and one that is not
    /// there is not answered as missing; with the id both are answered.
    #[tokio::test]
    async fn an_empty_directory_is_removed_only_under_the_root_with_its_id() {
        use crate::infrastructure::storage::root_mark::{take_root, TAKE_ROOT_COMMAND};

        let scratch = tempfile::tempdir().expect("scratch root");
        let root_id = take_root(scratch.path()).expect("the root is taken");
        let provider = LocalHostStorageProvider::with_volumes_root_id(scratch.path(), root_id);
        let empty = "/aegis/volumes/tenant/volume/empty";
        provider.create_directory(empty).await.expect("create");
        let mark = scratch.path().join("aegis/volumes/.aegis-root-id");
        let own = std::fs::read(&mark).expect("the root holds its id");

        std::fs::write(&mark, uuid::Uuid::new_v4().to_string()).unwrap();
        for path in [empty, "/aegis/volumes/tenant/volume/missing"] {
            let answer = provider.delete_empty_directory(path).await;
            assert!(
                matches!(&answer, Err(StorageError::IoError(said)) if said.contains(TAKE_ROOT_COMMAND)),
                "{path}: {answer:?}"
            );
        }
        assert!(scratch.path().join(&empty[1..]).is_dir());

        std::fs::write(&mark, own).unwrap();
        provider
            .delete_empty_directory(empty)
            .await
            .expect("delete");
        let answer = provider.delete_empty_directory(empty).await;
        assert!(
            matches!(answer, Err(StorageError::NotFound(_))),
            "once it is gone: {answer:?}"
        );
    }

    /// ITEM-1516: a path that would leave the provider's root, by a `..`
    /// segment in any spelling or a backslash, is refused, and nothing
    /// outside the root is read or removed.
    #[tokio::test]
    async fn a_path_out_of_the_root_is_refused() {
        let scratch = tempfile::tempdir().expect("scratch");
        std::fs::write(scratch.path().join("secret.txt"), b"other tenant").expect("fixture");
        let provider =
            LocalHostStorageProvider::new(scratch.path().join("volume")).expect("provider");

        for path in [
            "/../secret.txt",
            "/dir/../../secret.txt",
            "/..\\secret.txt",
            "/%2e%2e/secret.txt",
        ] {
            let stat = provider.stat(path).await;
            assert!(
                matches!(stat, Err(StorageError::InvalidPath(_))),
                "stat of {path:?}: {stat:?}"
            );
            let deleted = provider.delete_file(path).await;
            assert!(
                matches!(deleted, Err(StorageError::InvalidPath(_))),
                "delete of {path:?}: {deleted:?}"
            );
        }
        assert!(
            scratch.path().join("secret.txt").exists(),
            "a file outside the root was removed"
        );
    }

    /// A storage root with one volume, `/aegis/volumes/t/v`, and a directory
    /// `beside` the root that holds `kept.txt`. The volume holds three links:
    /// `folder` to `beside`, `file` to `beside/kept.txt` and `gone` to a name
    /// in `beside` that is not there.
    fn a_volume_with_links() -> (tempfile::TempDir, LocalHostStorageProvider) {
        use std::os::unix::fs::symlink;
        let scratch = tempfile::tempdir().expect("scratch");
        let beside = scratch.path().join("beside");
        std::fs::create_dir(&beside).expect("beside");
        std::fs::write(beside.join("kept.txt"), b"kept").expect("kept.txt");
        let root = scratch.path().join("root");
        let volume = root.join("aegis/volumes/t/v");
        std::fs::create_dir_all(&volume).expect("volume");
        symlink(&beside, volume.join("folder")).expect("folder");
        symlink(beside.join("kept.txt"), volume.join("file")).expect("file");
        symlink(beside.join("new.txt"), volume.join("gone")).expect("gone");
        let provider = LocalHostStorageProvider::new(&root).expect("provider");
        (scratch, provider)
    }

    /// What `beside` holds: `kept.txt` alone, as it was made.
    fn assert_beside_is_as_it_was(scratch: &tempfile::TempDir) {
        let beside = scratch.path().join("beside");
        let names: Vec<_> = std::fs::read_dir(&beside)
            .expect("beside")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(names, ["kept.txt"]);
        assert_eq!(std::fs::read(beside.join("kept.txt")).unwrap(), b"kept");
    }

    /// A link is an entry of its own: it is listed and reported as a link, and
    /// no operation goes through it, as a path's last name or on the way.
    #[tokio::test]
    async fn a_link_in_a_volume_is_an_entry_of_its_own() {
        let (scratch, provider) = a_volume_with_links();
        let at = |name: &str| format!("/aegis/volumes/t/v/{name}");
        let refused = |what: &str, answer: Result<(), StorageError>| {
            assert!(
                matches!(answer, Err(StorageError::InvalidPath(_))),
                "{what}: {answer:?}"
            );
        };

        let mut listed: Vec<_> = provider
            .readdir("/aegis/volumes/t/v")
            .await
            .expect("the volume is listed")
            .into_iter()
            .map(|entry| (entry.name, entry.file_type))
            .collect();
        listed.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            listed,
            ["file", "folder", "gone"].map(|name| (name.to_string(), FileType::Symlink))
        );
        for name in ["file", "folder", "gone"] {
            let there = provider.stat(&at(name)).await.expect("stat of a link");
            assert_eq!(there.file_type, FileType::Symlink, "{name}");
        }

        for name in ["file", "folder/kept.txt"] {
            let path = at(name);
            let handle = FileHandle(path.as_bytes().to_vec());
            for mode in [
                OpenMode::ReadOnly,
                OpenMode::WriteOnly,
                OpenMode::ReadWrite,
                OpenMode::Create,
            ] {
                refused(name, provider.open_file(&path, mode).await.map(drop));
            }
            refused(name, provider.read_at(&handle, 0, 4).await.map(drop));
            refused(name, provider.write_at(&handle, 0, b"new").await.map(drop));
            refused(name, provider.truncate(&path, 0).await);
            refused(name, provider.set_mode(&path, 0o755).await);
            refused(name, provider.create_file(&path, 0o755).await.map(drop));
        }
        refused(
            "create at a link that leads nowhere",
            provider.create_file(&at("gone"), 0o644).await.map(drop),
        );

        let new = bytes::Bytes::from_static(b"new");
        std::fs::write(scratch.path().join("root/aegis/volumes/t/v/own"), b"own").unwrap();
        for (what, answer) in [
            (
                "stat",
                provider.stat(&at("folder/kept.txt")).await.map(drop),
            ),
            ("readdir", provider.readdir(&at("folder")).await.map(drop)),
            (
                "create_directory",
                provider.create_directory(&at("folder/a/b")).await,
            ),
            (
                "write_new_file",
                provider
                    .write_new_file(&at("folder/new.txt"), 0o644, new)
                    .await,
            ),
            (
                "delete_file",
                provider.delete_file(&at("folder/kept.txt")).await,
            ),
            (
                "delete_directory",
                provider.delete_directory(&at("folder/kept.txt")).await,
            ),
            (
                "rename from",
                provider.rename(&at("folder/kept.txt"), &at("taken")).await,
            ),
            (
                "rename to",
                provider.rename(&at("own"), &at("folder/own")).await,
            ),
        ] {
            refused(what, answer);
        }
        assert_beside_is_as_it_was(&scratch);
    }

    /// A directory's folder on the host is the one its files are read from,
    /// and there is none for a directory that is not there or behind a link.
    #[tokio::test]
    async fn a_directorys_folder_on_the_host_is_under_the_mount_point() {
        let (scratch, provider) = a_volume_with_links();
        let volume = "/aegis/volumes/t/v";
        assert_eq!(
            provider.host_folder(volume).await.expect("the folder"),
            scratch.path().join("root/aegis/volumes/t/v")
        );
        let missing = provider.host_folder("/aegis/volumes/t/w").await;
        assert!(
            matches!(missing, Err(StorageError::NotFound(_))),
            "{missing:?}"
        );
        for path in ["/aegis/volumes/t/v/folder", "/aegis/volumes/t/../t/v"] {
            let refused = provider.host_folder(path).await;
            assert!(
                matches!(refused, Err(StorageError::InvalidPath(_))),
                "{path}: {refused:?}"
            );
        }
    }

    /// A link is removed, moved and replaced itself, and a directory that
    /// holds links is deleted without what they name.
    #[tokio::test]
    async fn a_link_is_removed_and_replaced_itself() {
        let (scratch, provider) = a_volume_with_links();
        let volume = scratch.path().join("root/aegis/volumes/t/v");

        provider
            .delete_file("/aegis/volumes/t/v/file")
            .await
            .expect("delete a link");
        assert!(volume.join("file").symlink_metadata().is_err());

        provider
            .write_new_file(
                "/aegis/volumes/t/v/gone",
                0o644,
                bytes::Bytes::from_static(b"new"),
            )
            .await
            .expect("write in a link's place");
        assert!(volume.join("gone").symlink_metadata().unwrap().is_file());

        provider
            .rename("/aegis/volumes/t/v/folder", "/aegis/volumes/t/v/moved")
            .await
            .expect("move a link");
        assert!(volume
            .join("moved")
            .symlink_metadata()
            .unwrap()
            .is_symlink());

        provider
            .delete_directory("/aegis/volumes/t/v")
            .await
            .expect("delete the volume");
        assert!(!volume.exists());
        assert_beside_is_as_it_was(&scratch);
    }

    /// ITEM-671: a repository's folder takes files and folders, and no link:
    /// neither one itself, nor in a folder, nor by a folder taking its name.
    #[tokio::test]
    async fn a_repositorys_folder_takes_no_link() {
        let (scratch, provider) = a_volume_with_links();
        let volume = scratch.path().join("root/aegis/volumes/t/v");
        let at = |name: &str| format!("/aegis/volumes/t/v/{name}");
        std::fs::create_dir_all(volume.join(".git/refs")).unwrap();
        std::fs::create_dir_all(volume.join("holds/deep")).unwrap();
        std::os::unix::fs::symlink(
            scratch.path().join("beside"),
            volume.join("holds/deep/link"),
        )
        .unwrap();

        for (from, to) in [
            ("file", ".git/index"),
            ("gone", ".git/index"),
            ("folder", ".git/refs/heads"),
            ("holds", ".git/refs/heads"),
            ("folder", "sub/.git"),
            ("holds", "sub/.git"),
        ] {
            std::fs::create_dir_all(volume.join("sub")).unwrap();
            let answer = provider.rename(&at(from), &at(to)).await;
            assert!(
                matches!(answer, Err(StorageError::InvalidPath(_))),
                "{from} to {to}: {answer:?}"
            );
            assert!(volume.join(from).symlink_metadata().is_ok(), "{from}");
            assert!(volume.join(to).symlink_metadata().is_err(), "{to}");
        }

        std::fs::write(volume.join("plain"), b"plain").unwrap();
        std::fs::create_dir_all(volume.join("heads/a")).unwrap();
        for (from, to) in [
            ("plain", ".git/index"),
            ("heads", ".git/refs/heads"),
            ("holds", "moved"),
            (".git", "sub/.git"),
        ] {
            let answer = provider.rename(&at(from), &at(to)).await;
            assert!(answer.is_ok(), "{from} to {to}: {answer:?}");
        }
        assert!(volume.join("sub/.git/refs/heads/a").is_dir());
        assert_beside_is_as_it_was(&scratch);
    }

    /// The storage root and the volumes' root are the node owner's to place:
    /// either may be a link to another disk.
    #[tokio::test]
    async fn the_roots_may_lie_behind_a_link() {
        use std::os::unix::fs::symlink;
        let scratch = tempfile::tempdir().expect("scratch");
        let disk = scratch.path().join("disk");
        std::fs::create_dir_all(disk.join("root/aegis")).expect("root");
        std::fs::create_dir(disk.join("volumes")).expect("volumes");
        symlink(disk.join("volumes"), disk.join("root/aegis/volumes")).expect("volumes link");
        symlink(disk.join("root"), scratch.path().join("root")).expect("root link");
        let provider =
            LocalHostStorageProvider::new(scratch.path().join("root")).expect("provider");

        let volume = "/aegis/volumes/t/v";
        provider.create_directory(volume).await.expect("create");
        let handle = provider
            .create_file(&format!("{volume}/f"), 0o644)
            .await
            .expect("create f");
        provider.write_at(&handle, 0, b"f").await.expect("write f");
        assert_eq!(std::fs::read(disk.join("volumes/t/v/f")).unwrap(), b"f");
        assert_eq!(provider.read_at(&handle, 0, 9).await.unwrap(), b"f");
        provider.delete_directory(volume).await.expect("delete");
        assert!(!disk.join("volumes/t/v").exists());
    }

    /// ITEM-1418: a file is created on the host with the mode it is created
    /// with, held to git's two, and `stat` reports a file's mode as one of
    /// the two and a directory's as 0755, whatever the host holds (ADR-036
    /// Update `file-modes-2026-12-22`, M2 and M3).
    #[cfg(unix)]
    #[tokio::test]
    async fn create_file_keeps_its_mode_and_stat_reports_it() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().expect("scratch root");
        let provider = LocalHostStorageProvider::new(root.path()).expect("provider");

        provider
            .create_file("/run.sh", 0o100755)
            .await
            .expect("create run.sh");
        provider
            .create_file("/README", 0o644)
            .await
            .expect("create README");
        let host_mode = |name: &str| {
            std::fs::metadata(root.path().join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777
        };
        assert_eq!((host_mode("run.sh"), host_mode("README")), (0o755, 0o644));
        assert_eq!(provider.stat("/run.sh").await.unwrap().mode, 0o755);
        assert_eq!(provider.stat("/README").await.unwrap().mode, 0o644);

        std::fs::set_permissions(
            root.path().join("README"),
            std::fs::Permissions::from_mode(0o664),
        )
        .unwrap();
        assert_eq!(provider.stat("/README").await.unwrap().mode, 0o644);
        assert_eq!(provider.stat("/").await.unwrap().mode, 0o755);
    }

    /// zaru ITEM-1781: a new file is on the host whole, with its mode and its
    /// parent directories, or not at all.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_new_file_is_there_whole_or_not_at_all() {
        let root = tempfile::tempdir().expect("scratch root");
        let provider = LocalHostStorageProvider::new(root.path()).expect("provider");
        let echo = bytes::Bytes::from_static(b"echo hi\n");

        provider
            .write_new_file("/bin/run.sh", 0o100755, echo.clone())
            .await
            .expect("write run.sh");
        assert_eq!(
            std::fs::read(root.path().join("bin/run.sh")).unwrap(),
            b"echo hi\n"
        );
        assert_eq!(provider.stat("/bin/run.sh").await.unwrap().mode, 0o755);

        // A directory stands where the file would go: it is refused, and
        // nothing of it is left beside.
        std::fs::create_dir_all(root.path().join("taken/inside")).unwrap();
        provider
            .write_new_file("/taken", 0o644, echo)
            .await
            .expect_err("a file over a directory");
        let mut left: Vec<String> = std::fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["bin", "taken"]);
    }

    /// ITEM-1418: `set_mode` keeps a file's new mode on the host, held to
    /// git's two, and `stat` reports it (ADR-036 Update
    /// `file-modes-2026-12-22`, M5).
    #[cfg(unix)]
    #[tokio::test]
    async fn set_mode_keeps_the_files_new_mode() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().expect("scratch root");
        let provider = LocalHostStorageProvider::new(root.path()).expect("provider");
        let path = "/run.sh";
        provider.create_file(path, 0o644).await.expect("create");

        provider.set_mode(path, 0o755).await.expect("chmod");
        let host_mode = std::fs::metadata(root.path().join("run.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(host_mode, 0o755);
        assert_eq!(provider.stat(path).await.unwrap().mode, 0o755);

        provider.set_mode(path, 0o644).await.expect("chmod");
        assert_eq!(provider.stat(path).await.unwrap().mode, 0o644);
    }
}
