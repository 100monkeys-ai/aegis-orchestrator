// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A folder of a person's volume as one ZIP file (AEGIS ADR-079 SD3;
//! aegis-architecture ITEM-97).
//!
//! The folder is listed first, with all that is below it, so that one past
//! the limits is refused before anything is sent. Then the ZIP is made while
//! it is sent: a file is read a part at a time, so neither the folder nor any
//! file of it is ever whole in memory. All that is kept is one line per entry,
//! which the format wants again at its end; [`ZipLimits`] bounds how many
//! lines, and how many ZIPs are made at once (ITEM-469). The files are stored as they are, not
//! compressed: that keeps the work small, and most large files are compressed
//! already. A file's checksum is only known once it was read, so it follows
//! the file (the format's data descriptor), and what passes 4 GB is written in
//! the format's 64-bit fields (Zip64).

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use chrono::{DateTime, Datelike, Timelike, Utc};
use parking_lot::Mutex;

use super::{Expected, FileOperationsError, FileOperationsService};
use crate::domain::fsal::FsalError;
use crate::domain::storage::{DirEntry, FileType, StorageError};
use crate::domain::tenant::TenantId;
use crate::domain::volume::{Volume, VolumeId};

/// The most bytes read from storage at once.
const PART_BYTES: u64 = 2 * 1024 * 1024;

/// How many ZIPs are made at once, and how much one may hold.
#[derive(Debug, Clone, Copy)]
struct ZipLimits {
    /// ZIPs at once for one person, whichever workspace they act in.
    per_person: usize,
    /// ZIPs at once on this core, whoever they are for.
    per_core: usize,
    /// The files and folders in one ZIP. It stays clearly below the 100,000
    /// entries storage lists of one folder; a longer folder is refused by
    /// the listing itself.
    entries: usize,
    /// The length of all their paths together, which the ZIP keeps until its
    /// end.
    path_bytes: usize,
}

impl Default for ZipLimits {
    fn default() -> Self {
        Self {
            per_person: 2,
            per_core: 32,
            entries: 50_000,
            path_bytes: 16 * 1024 * 1024,
        }
    }
}

/// Why [`FileOperationsService::open_folder`] began no ZIP.
#[derive(Debug, thiserror::Error)]
pub enum FolderZipError {
    /// The person has as many ZIPs running as one person may.
    #[error(
        "{0} folders are being downloaded for you already: wait until one of them is finished, then try again"
    )]
    Running(usize),
    /// This core makes as many ZIPs as it may.
    #[error("too many folders are being downloaded at the moment: try again in a few minutes")]
    Full,
    /// The folder holds more than one ZIP may.
    #[error(
        "the folder is too large for one download: at most {entries} files and folders, their paths together no longer than {path_bytes} bytes; download a smaller folder"
    )]
    TooLarge { entries: usize, path_bytes: usize },
    #[error(transparent)]
    File(#[from] FileOperationsError),
}

/// The ZIPs being made, counted for each person by their subject.
#[derive(Default)]
pub(super) struct FolderZips {
    limits: ZipLimits,
    running: Mutex<HashMap<String, usize>>,
}

impl FolderZips {
    /// A place for one more ZIP of `person`, held until it is dropped.
    fn place(self: &Arc<Self>, person: &str) -> Result<ZipPlace, FolderZipError> {
        let mut running = self.running.lock();
        let own = running.get(person).copied().unwrap_or(0);
        if own >= self.limits.per_person {
            return Err(FolderZipError::Running(own));
        }
        if running.values().sum::<usize>() >= self.limits.per_core {
            return Err(FolderZipError::Full);
        }
        running.insert(person.to_string(), own + 1);
        Ok(ZipPlace {
            zips: self.clone(),
            person: person.to_string(),
        })
    }
}

/// One of a person's places. The ZIP owns it, so it is given back however the
/// download ends: at its end, at an error, or when the person closes the page.
struct ZipPlace {
    zips: Arc<FolderZips>,
    person: String,
}

impl Drop for ZipPlace {
    fn drop(&mut self) {
        let mut running = self.zips.running.lock();
        let left = running.get(&self.person).copied().unwrap_or(0);
        if left > 1 {
            running.insert(self.person.clone(), left - 1);
        } else {
            running.remove(&self.person);
        }
    }
}

/// What one ZIP holds so far, against its limits.
struct Held {
    limits: ZipLimits,
    entries: usize,
    path_bytes: usize,
}

impl Held {
    fn add(&mut self, path: &str) -> Result<(), FolderZipError> {
        self.entries += 1;
        self.path_bytes += path.len();
        if self.entries > self.limits.entries || self.path_bytes > self.limits.path_bytes {
            return Err(FolderZipError::TooLarge {
                entries: self.limits.entries,
                path_bytes: self.limits.path_bytes,
            });
        }
        Ok(())
    }
}

/// An entry found below the ZIP's folder.
struct Found {
    /// Its path below the ZIP's folder; starts with `/`.
    below: String,
    /// It was listed as a folder, so what it holds was found with it.
    is_folder: bool,
}

/// A folder being sent as a ZIP ([`FileOperationsService::next_of_zip`]).
pub struct FolderZip {
    volume: Volume,
    owner: String,
    /// The folder's path, "" for the volume's root.
    root: String,
    /// What is still to send, each folder before what it holds.
    found: VecDeque<Found>,
    held: Held,
    file: Option<FileInZip>,
    zip: ZipFormat,
    ended: bool,
    _place: ZipPlace,
}

/// The file being sent.
struct FileInZip {
    path: String,
    size: u64,
    sent: u64,
    crc: u32,
}

impl FileOperationsService {
    /// The folder at `path`, to be sent as a ZIP. It is listed whole here, so
    /// a folder past the limits is refused before the first byte.
    pub async fn open_folder(
        &self,
        volume_id: &VolumeId,
        tenant_id: &TenantId,
        owner: &str,
        path: &str,
    ) -> Result<FolderZip, FolderZipError> {
        let volume = self
            .fsal
            .authorize_for_user(tenant_id, owner, volume_id)
            .await
            .map_err(FileOperationsError::from)?;
        self.sanitize_and_resolve(path, &volume)?;
        match self.fsal.getattr_for_user(&volume, path).await {
            Ok(attrs) if attrs.file_type != FileType::Directory => {
                return Err(FileOperationsError::NotADirectory(path.to_string()).into());
            }
            Ok(_) => {}
            Err(e) => {
                return Err(self
                    .fsal_failure(path, &volume, Expected::Directory, e)
                    .await
                    .into())
            }
        }
        let place = self.zips.place(owner)?;
        let root = self.sanitize(path)?.trim_end_matches('/').to_string();
        let mut held = Held {
            limits: self.zips.limits,
            entries: 0,
            path_bytes: 0,
        };
        let found = self
            .find_below(&volume, owner, &root, String::new(), &mut held)
            .await?;
        Ok(FolderZip {
            volume,
            owner: owner.to_string(),
            root,
            found,
            held,
            file: None,
            zip: ZipFormat::default(),
            ended: false,
            _place: place,
        })
    }

    /// All that is below `folder`, itself a path below `root`: each folder
    /// before what it holds. A link is left out. An error once `held` is past its limits. One
    /// folder is listed at a time: a listing is whole in memory before it can
    /// be counted.
    async fn find_below(
        &self,
        volume: &Volume,
        owner: &str,
        root: &str,
        folder: String,
        held: &mut Held,
    ) -> Result<VecDeque<Found>, FolderZipError> {
        let mut found = VecDeque::new();
        let mut folders = vec![folder];
        while let Some(folder) = folders.pop() {
            let entries = self.listing_for_zip(volume, owner, root, &folder).await?;
            for entry in entries {
                if entry.file_type == FileType::Symlink {
                    continue;
                }
                let below = format!("{folder}/{}", entry.name);
                held.add(&below)?;
                let is_folder = entry.file_type == FileType::Directory;
                if is_folder {
                    folders.push(below.clone());
                }
                found.push_back(Found { below, is_folder });
            }
        }
        Ok(found)
    }

    /// What `folder`, a path below `root`, holds: nothing when it was deleted
    /// since it was found.
    async fn listing_for_zip(
        &self,
        volume: &Volume,
        owner: &str,
        root: &str,
        folder: &str,
    ) -> Result<Vec<DirEntry>, FileOperationsError> {
        let path = match format!("{root}{folder}") {
            path if path.is_empty() => "/".to_string(),
            path => path,
        };
        match self.fsal.readdir_for_user(volume, owner, &path).await {
            Ok(entries) => Ok(entries),
            Err(e) if is_missing(&e) => Ok(Vec::new()),
            Err(e) => Err(self
                .fsal_failure(&path, volume, Expected::Directory, e)
                .await),
        }
    }

    /// The next bytes of `zip`, `None` after its last. What was deleted since
    /// its folder was listed is left out; a file that changed its length while
    /// it was read, or cannot be read, is an error, never a ZIP that looks
    /// whole.
    pub async fn next_of_zip(
        &self,
        zip: &mut FolderZip,
    ) -> Result<Option<Vec<u8>>, FileOperationsError> {
        loop {
            if let Some(mut file) = zip.file.take() {
                if file.sent == file.size {
                    return Ok(Some(zip.zip.end_file(file.crc)));
                }
                let part = self.part_of_zip(zip, &file).await?;
                file.sent += part.len() as u64;
                file.crc = crc32(file.crc, &part);
                zip.zip.sent(part.len());
                zip.file = Some(file);
                return Ok(Some(part));
            }

            if let Some(Found { below, is_folder }) = zip.found.pop_front() {
                let path = format!("{}{below}", zip.root);
                let attrs = match self.fsal.getattr_for_user(&zip.volume, &path).await {
                    Ok(attrs) => attrs,
                    Err(e) if is_missing(&e) => continue,
                    Err(e) => {
                        return Err(self.zip_failure(zip, &path, Expected::Existing, e).await)
                    }
                };
                let modified = DateTime::from_timestamp(attrs.mtime, 0).unwrap_or_default();
                let name = &below[1..];
                if attrs.file_type == FileType::Directory {
                    let bytes = zip.zip.folder(name, modified);
                    if !is_folder {
                        // A file may have become a folder: what it holds is
                        // found now, and counts as the rest does.
                        let more = self
                            .find_below(&zip.volume, &zip.owner, &zip.root, below, &mut zip.held)
                            .await
                            .map_err(|e| match e {
                                FolderZipError::File(e) => e,
                                e => FileOperationsError::Fsal(e.to_string()),
                            })?;
                        zip.found.extend(more);
                    }
                    return Ok(Some(bytes));
                }
                let bytes = zip.zip.start_file(name, modified, attrs.size);
                zip.file = Some(FileInZip {
                    path,
                    size: attrs.size,
                    sent: 0,
                    crc: 0,
                });
                return Ok(Some(bytes));
            }

            if zip.ended {
                return Ok(None);
            }
            zip.ended = true;
            return Ok(Some(zip.zip.end()));
        }
    }

    /// The next part of `file`, never empty and never short.
    async fn part_of_zip(
        &self,
        zip: &FolderZip,
        file: &FileInZip,
    ) -> Result<Vec<u8>, FileOperationsError> {
        let length = (file.size - file.sent).min(PART_BYTES);
        let read = self
            .fsal
            .read_for_user(
                &zip.volume,
                &zip.owner,
                &file.path,
                file.sent,
                length as usize,
            )
            .await;
        match read {
            Ok(part) if part.len() as u64 == length => Ok(part),
            Ok(part) => Err(FileOperationsError::Fsal(format!(
                "the file changed while it was read: {} bytes of {length} at {}",
                part.len(),
                file.sent
            ))),
            Err(e) => Err(self.zip_failure(zip, &file.path, Expected::File, e).await),
        }
    }

    async fn zip_failure(
        &self,
        zip: &FolderZip,
        path: &str,
        expected: Expected,
        e: FsalError,
    ) -> FileOperationsError {
        self.fsal_failure(path, &zip.volume, expected, e).await
    }
}

fn is_missing(e: &FsalError) -> bool {
    matches!(
        e,
        FsalError::Storage(StorageError::FileNotFound(_) | StorageError::NotFound(_))
    )
}

/// The largest number a 32-bit field holds; there it means that the 64-bit
/// field beside it holds the number.
const IN_64_BITS: u32 = u32::MAX;

/// The bytes of a ZIP around its files' own (PKWARE's APPNOTE.TXT, 6.3.10).
#[derive(Default)]
struct ZipFormat {
    /// How many bytes of the ZIP have been sent.
    at: u64,
    entries: Vec<ZipEntry>,
}

struct ZipEntry {
    /// The path in the ZIP; a folder's ends with `/`.
    name: String,
    /// The date and time as MS-DOS writes them.
    modified: u32,
    size: u64,
    crc: u32,
    /// Where in the ZIP its header is.
    at: u64,
}

impl ZipEntry {
    fn is_folder(&self) -> bool {
        self.name.ends_with('/')
    }

    /// The fields the header before an entry and its line at the end share:
    /// version 4.5, a checksum that follows the file, a name in UTF-8, stored.
    fn head(&self) -> Vec<u8> {
        let flags: u16 = if self.is_folder() { 0x0800 } else { 0x0808 };
        let mut head = Vec::with_capacity(self.name.len() + 80);
        head.extend(45u16.to_le_bytes());
        head.extend(flags.to_le_bytes());
        head.extend(0u16.to_le_bytes());
        head.extend(self.modified.to_le_bytes());
        head
    }

    fn is_large(&self) -> bool {
        self.size >= u64::from(IN_64_BITS)
    }
}

impl ZipFormat {
    fn sent(&mut self, bytes: usize) {
        self.at += bytes as u64;
    }

    fn folder(&mut self, name: &str, modified: DateTime<Utc>) -> Vec<u8> {
        self.start(format!("{name}/"), modified, 0)
    }

    fn start_file(&mut self, name: &str, modified: DateTime<Utc>, size: u64) -> Vec<u8> {
        self.start(name.to_string(), modified, size)
    }

    fn start(&mut self, name: String, modified: DateTime<Utc>, size: u64) -> Vec<u8> {
        let entry = ZipEntry {
            // Windows reads a backslash in a name as a folder's end.
            name: name.replace('\\', "_"),
            modified: dos_time(modified),
            size,
            crc: 0,
            at: self.at,
        };
        // The sizes are given after the file; a large one's header says
        // already that they are 64 bits long.
        let (size, extra) = if entry.is_large() {
            (IN_64_BITS, zip64_extra(&[0, 0]))
        } else {
            (0, Vec::new())
        };
        let mut bytes = b"PK\x03\x04".to_vec();
        bytes.extend(entry.head());
        bytes.extend(0u32.to_le_bytes());
        bytes.extend(size.to_le_bytes());
        bytes.extend(size.to_le_bytes());
        bytes.extend((entry.name.len() as u16).to_le_bytes());
        bytes.extend((extra.len() as u16).to_le_bytes());
        bytes.extend(entry.name.as_bytes());
        bytes.extend(extra);
        self.sent(bytes.len());
        self.entries.push(entry);
        bytes
    }

    /// What follows the bytes of the file started last.
    fn end_file(&mut self, crc: u32) -> Vec<u8> {
        let mut bytes = b"PK\x07\x08".to_vec();
        bytes.extend(crc.to_le_bytes());
        if let Some(entry) = self.entries.last_mut() {
            entry.crc = crc;
            for _ in 0..2 {
                if entry.is_large() {
                    bytes.extend(entry.size.to_le_bytes());
                } else {
                    bytes.extend((entry.size as u32).to_le_bytes());
                }
            }
        }
        self.sent(bytes.len());
        bytes
    }

    /// The end of the ZIP: a line for each entry, and where they start.
    fn end(&mut self) -> Vec<u8> {
        // A line's fixed fields and its 64-bit ones, then what ends the ZIP:
        // reserved at once, so a long list is not copied while it grows.
        let lines = self.entries.iter().map(|entry| entry.name.len() + 46 + 28);
        let mut bytes = Vec::with_capacity(lines.sum::<usize>() + 98);
        for entry in &self.entries {
            let mut wide = Vec::new();
            let mut narrow = |value: u64| {
                if value >= u64::from(IN_64_BITS) {
                    wide.push(value);
                    IN_64_BITS
                } else {
                    value as u32
                }
            };
            let (size, stored) = (narrow(entry.size), narrow(entry.size));
            let at = narrow(entry.at);
            let extra = zip64_extra(&wide);
            let attributes: u32 = if entry.is_folder() { 0x10 } else { 0 };
            bytes.extend(b"PK\x01\x02");
            bytes.extend(45u16.to_le_bytes());
            bytes.extend(entry.head());
            bytes.extend(entry.crc.to_le_bytes());
            bytes.extend(stored.to_le_bytes());
            bytes.extend(size.to_le_bytes());
            bytes.extend((entry.name.len() as u16).to_le_bytes());
            bytes.extend((extra.len() as u16).to_le_bytes());
            // No comment, the first disk, no internal attributes.
            bytes.extend([0u8; 6]);
            bytes.extend(attributes.to_le_bytes());
            bytes.extend(at.to_le_bytes());
            bytes.extend(entry.name.as_bytes());
            bytes.extend(extra);
        }

        let count = self.entries.len() as u64;
        let length = bytes.len() as u64;
        let is_wide = count >= u64::from(u16::MAX)
            || length >= u64::from(IN_64_BITS)
            || self.at >= u64::from(IN_64_BITS);
        if is_wide {
            let end = self.at + length;
            bytes.extend(b"PK\x06\x06");
            bytes.extend(44u64.to_le_bytes());
            bytes.extend(45u16.to_le_bytes());
            bytes.extend(45u16.to_le_bytes());
            bytes.extend([0u8; 8]);
            for value in [count, count, length, self.at] {
                bytes.extend(value.to_le_bytes());
            }
            bytes.extend(b"PK\x06\x07");
            bytes.extend(0u32.to_le_bytes());
            bytes.extend(end.to_le_bytes());
            bytes.extend(1u32.to_le_bytes());
        }
        let count = count.min(u64::from(u16::MAX)) as u16;
        bytes.extend(b"PK\x05\x06");
        bytes.extend([0u8; 4]);
        bytes.extend(count.to_le_bytes());
        bytes.extend(count.to_le_bytes());
        for value in [length, self.at] {
            let value = value.min(u64::from(IN_64_BITS)) as u32;
            bytes.extend(value.to_le_bytes());
        }
        bytes.extend(0u16.to_le_bytes());
        bytes
    }
}

/// The extra field that holds `values` in 64 bits, empty for none.
fn zip64_extra(values: &[u64]) -> Vec<u8> {
    if values.is_empty() {
        return Vec::new();
    }
    let mut extra = 1u16.to_le_bytes().to_vec();
    extra.extend((8 * values.len() as u16).to_le_bytes());
    for value in values {
        extra.extend(value.to_le_bytes());
    }
    extra
}

/// `at` as MS-DOS writes it, the date in the upper half: from 1980 on, in
/// steps of two seconds.
fn dos_time(at: DateTime<Utc>) -> u32 {
    let year = at.year().clamp(1980, 2107) as u32 - 1980;
    let date = (year << 9) | (at.month() << 5) | at.day();
    let time = (at.hour() << 11) | (at.minute() << 5) | (at.second() / 2);
    (date << 16) | time
}

const CRC_OF_BYTE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut byte = 0;
    while byte < 256 {
        let mut crc = byte as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 == 1 {
                0xEDB8_8320 ^ (crc >> 1)
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[byte] = crc;
        byte += 1;
    }
    table
};

/// The CRC-32 of what `crc` covers followed by `data`; 0 covers nothing.
fn crc32(crc: u32, data: &[u8]) -> u32 {
    !data.iter().fold(!crc, |crc, byte| {
        CRC_OF_BYTE[((crc ^ u32::from(*byte)) & 0xFF) as usize] ^ (crc >> 8)
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use async_trait::async_trait;

    use super::*;
    use crate::domain::events::StorageEvent;
    use crate::domain::fsal::{AegisFSAL, EventPublisher};
    use crate::domain::repository::VolumeRepository;
    use crate::domain::volume::{StorageClass, VolumeBackend, VolumeOwnership};
    use crate::infrastructure::repositories::{
        InMemoryAgentRepository, InMemoryExecutionRepository, InMemoryVolumeRepository,
    };
    use crate::infrastructure::storage::LocalHostStorageProvider;

    const OWNER: &str = "u-item-97-zip";
    const ANOTHER: &str = "u-item-469-another";

    struct NoEvents;

    #[async_trait]
    impl EventPublisher for NoEvents {
        async fn publish_storage_event(&self, _: StorageEvent) {}
    }

    /// A volume of `owner` in `tenant`, in this machine's `/hosts/<id>`.
    fn a_volume(tenant: &TenantId, owner: &str) -> Volume {
        let id = VolumeId::new();
        let mut volume = Volume::new(
            "papers".to_string(),
            tenant.clone(),
            StorageClass::persistent(),
            VolumeBackend::HostPath {
                path: PathBuf::from(format!("/hosts/{id}")),
            },
            1024,
            VolumeOwnership::persistent(owner),
        )
        .unwrap();
        volume.id = id;
        volume.mark_available().unwrap();
        volume
    }

    /// A person's volume in a directory of this machine.
    struct Person {
        _dir: tempfile::TempDir,
        root: PathBuf,
        volumes: Arc<InMemoryVolumeRepository>,
        volume: VolumeId,
        tenant: TenantId,
        service: FileOperationsService,
    }

    impl Person {
        async fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let tenant = TenantId::for_consumer_user(OWNER).unwrap();
            let volume = a_volume(&tenant, OWNER);
            let id = volume.id;
            let volumes = Arc::new(InMemoryVolumeRepository::new());
            volumes.save(&volume).await.unwrap();
            let root = dir.path().join(format!("hosts/{id}"));
            std::fs::create_dir_all(root.join("Müller 1/leer")).unwrap();
            let fsal = Arc::new(AegisFSAL::new(
                Arc::new(LocalHostStorageProvider::new(dir.path()).unwrap()),
                volumes.clone() as Arc<dyn VolumeRepository>,
                Arc::new(parking_lot::RwLock::new(HashMap::new())),
                Arc::new(NoEvents),
            ));
            let service = FileOperationsService::new(
                fsal,
                Arc::new(InMemoryExecutionRepository::new()),
                Arc::new(InMemoryAgentRepository::new()),
            );
            Self {
                _dir: dir,
                root,
                volumes,
                volume: id,
                tenant,
                service,
            }
        }

        /// The same person, with other limits.
        fn with_limits(mut self, limits: ZipLimits) -> Self {
            self.service.zips = Arc::new(FolderZips {
                limits,
                ..FolderZips::default()
            });
            self
        }

        async fn open(&self, path: &str) -> Result<FolderZip, FolderZipError> {
            self.service
                .open_folder(&self.volume, &self.tenant, OWNER, path)
                .await
        }

        /// Another, empty volume beside this one, of `owner` in `tenant`.
        async fn further_volume(&self, tenant: &TenantId, owner: &str) -> VolumeId {
            let volume = a_volume(tenant, owner);
            std::fs::create_dir_all(self.root.with_file_name(volume.id.to_string())).unwrap();
            self.volumes.save(&volume).await.unwrap();
            volume.id
        }

        /// The ZIP of the folder at `path`, and its longest single part.
        async fn zip(&self, path: &str) -> (Vec<u8>, usize) {
            let mut zip = self.open(path).await.unwrap();
            let (mut bytes, mut longest) = (Vec::new(), 0);
            while let Some(part) = self.service.next_of_zip(&mut zip).await.unwrap() {
                longest = longest.max(part.len());
                bytes.extend(part);
            }
            (bytes, longest)
        }
    }

    fn number(zip: &[u8], at: usize, bytes: usize) -> usize {
        let digits = zip[at..at + bytes].iter().rev();
        digits.fold(0, |number, digit| (number << 8) | usize::from(*digit))
    }

    /// The CRC-32 as its definition has it, a bit at a time.
    fn checksum(data: &[u8]) -> usize {
        let mut crc = u32::MAX;
        for byte in data {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                let carry = crc & 1;
                crc = (crc >> 1) ^ (0xEDB8_8320 * carry);
            }
        }
        !crc as usize
    }

    /// What `zip` holds, read as an unpacker does: from the lines at its end,
    /// each checked against the header and the bytes it points to.
    fn unpacked(zip: &[u8]) -> BTreeMap<String, Vec<u8>> {
        assert!(zip.len() >= 22, "there is no ZIP");
        let end = zip.len() - 22;
        assert_eq!(&zip[end..end + 4], b"PK\x05\x06");
        let mut line = number(zip, end + 16, 4);
        let mut held = BTreeMap::new();
        for _ in 0..number(zip, end + 10, 2) {
            assert_eq!(&zip[line..line + 4], b"PK\x01\x02");
            let (crc, size) = (number(zip, line + 16, 4), number(zip, line + 24, 4));
            let name = &zip[line + 46..line + 46 + number(zip, line + 28, 2)];
            let header = number(zip, line + 42, 4);
            assert_eq!(&zip[header..header + 4], b"PK\x03\x04");
            let start = header + 30 + name.len();
            assert_eq!(&zip[header + 30..start], name);
            let data = zip[start..start + size].to_vec();
            assert_eq!(checksum(&data), crc);
            line += 46 + name.len();
            held.insert(String::from_utf8(name.to_vec()).unwrap(), data);
        }
        assert_eq!(line, end, "something else is before the end");
        held
    }

    #[tokio::test]
    async fn a_folder_comes_as_a_zip_that_holds_all_of_it_and_is_never_whole_in_memory() {
        let person = Person::new().await;
        let film: Vec<u8> = (0..5 * 1024 * 1024 + 3).map(|n| (n % 251) as u8).collect();
        std::fs::write(person.root.join("Müller 1/film März.mp4"), &film).unwrap();
        std::fs::write(person.root.join("Müller 1/nichts.txt"), b"").unwrap();
        std::fs::write(person.root.join("outside.txt"), b"outside").unwrap();

        let (zip, longest) = person.zip("/Müller 1").await;

        let held = unpacked(&zip);
        assert_eq!(
            held.keys().collect::<Vec<_>>(),
            ["film März.mp4", "leer/", "nichts.txt"]
        );
        assert!(held["film März.mp4"] == film, "the film came out changed");
        assert!(longest <= PART_BYTES as usize, "{longest} bytes at once");
    }

    /// A link has no bytes of its own to send: it is left out, and the ZIP
    /// holds everything else.
    #[tokio::test]
    async fn a_link_is_left_out_of_the_zip() {
        use std::os::unix::fs::symlink;
        let person = Person::new().await;
        std::fs::write(person.root.join("b.txt"), b"b").unwrap();
        symlink("b.txt", person.root.join("c.txt")).unwrap();
        symlink("Müller 1", person.root.join("d")).unwrap();

        let held = unpacked(&person.zip("/").await.0);

        assert_eq!(
            held.keys().collect::<Vec<_>>(),
            ["Müller 1/", "Müller 1/leer/", "b.txt"]
        );
    }

    #[tokio::test]
    async fn the_whole_volume_comes_with_its_folders() {
        let person = Person::new().await;
        std::fs::write(person.root.join("Müller 1/leer/a.txt"), b"a").unwrap();
        std::fs::write(person.root.join("b.txt"), b"b").unwrap();

        let held = unpacked(&person.zip("/").await.0);

        assert_eq!(
            held.keys().collect::<Vec<_>>(),
            [
                "Müller 1/",
                "Müller 1/leer/",
                "Müller 1/leer/a.txt",
                "b.txt"
            ]
        );
        assert_eq!(held["Müller 1/leer/a.txt"], b"a");
    }

    #[tokio::test]
    async fn a_file_that_becomes_shorter_breaks_the_zip_off() {
        let person = Person::new().await;
        let path = person.root.join("Müller 1/leer/a.txt");
        std::fs::write(&path, b"long enough").unwrap();
        let mut zip = person.open("/Müller 1/leer").await.unwrap();
        let header = person.service.next_of_zip(&mut zip).await.unwrap();
        assert!(header.is_some());

        std::fs::write(&path, b"short").unwrap();

        assert!(person.service.next_of_zip(&mut zip).await.is_err());
    }

    #[tokio::test]
    async fn a_person_makes_two_zips_at_once_and_another_person_still_gets_one() {
        let person = Person::new().await;
        let tenant = TenantId::for_consumer_user(ANOTHER).unwrap();
        let volume = person.further_volume(&tenant, ANOTHER).await;
        let _first = person.open("/").await.unwrap();
        let _second = person.open("/").await.unwrap();

        let third = person.open("/").await.err().expect("a third ZIP was begun");

        let said = third.to_string();
        assert!(
            said.contains("wait until one of them is finished"),
            "{said}"
        );
        let service = &person.service;
        let others = service.open_folder(&volume, &tenant, ANOTHER, "/").await;
        assert!(others.is_ok(), "another person waits: {:?}", others.err());
    }

    #[tokio::test]
    async fn a_download_dropped_half_way_gives_its_place_back() {
        let person = Person::new().await;
        let mut first = person.open("/").await.unwrap();
        let _second = person.open("/").await.unwrap();
        let part = person.service.next_of_zip(&mut first).await.unwrap();
        assert!(part.is_some());
        assert!(person.open("/").await.is_err(), "a third ZIP was begun");

        drop(first);

        let next = person.open("/").await;
        assert!(next.is_ok(), "the place is still taken: {:?}", next.err());
    }

    #[tokio::test]
    async fn two_workspaces_of_one_person_share_the_places() {
        let person = Person::new().await;
        let workspace = TenantId::for_consumer_user("u-item-469-workspace").unwrap();
        let volume = person.further_volume(&workspace, OWNER).await;
        let service = &person.service;
        let there = || service.open_folder(&volume, &workspace, OWNER, "/");
        let _here = person.open("/").await.unwrap();
        let _there = there().await.unwrap();

        assert!(person.open("/").await.is_err(), "a third ZIP was begun");
        assert!(there().await.is_err(), "a third ZIP was begun there");
    }

    #[tokio::test]
    async fn the_core_makes_only_so_many_zips_at_once() {
        let person = Person::new().await.with_limits(ZipLimits {
            per_core: 1,
            ..ZipLimits::default()
        });
        let tenant = TenantId::for_consumer_user(ANOTHER).unwrap();
        let volume = person.further_volume(&tenant, ANOTHER).await;
        let service = &person.service;
        let another = || service.open_folder(&volume, &tenant, ANOTHER, "/");
        let running = person.open("/").await.unwrap();

        let refused = another().await.err();

        assert!(matches!(refused, Some(FolderZipError::Full)), "{refused:?}");
        drop(running);
        assert!(another().await.is_ok(), "the core's place is still taken");
    }

    /// Storage lists a folder of at most 100,000 entries: a listing of that
    /// length must be past the limit.
    #[test]
    fn a_listing_as_long_as_the_storage_gives_is_past_the_limit() {
        let mut held = Held {
            limits: ZipLimits::default(),
            entries: 0,
            path_bytes: 0,
        };
        let refused = (0..100_000).any(|n| held.add(&format!("/{n}")).is_err());

        assert!(refused, "the longest listing is within the limit");
    }

    #[tokio::test]
    async fn a_folder_past_a_limit_is_refused_before_its_first_byte() {
        // Below "/Müller 1": "/leer", "/leer/a.txt" and "/b.txt", 22 bytes.
        for (limits, fits) in [((3, 22), true), ((2, 22), false), ((3, 21), false)] {
            let (entries, path_bytes) = limits;
            let person = Person::new().await.with_limits(ZipLimits {
                entries,
                path_bytes,
                ..ZipLimits::default()
            });
            std::fs::write(person.root.join("Müller 1/leer/a.txt"), b"a").unwrap();
            std::fs::write(person.root.join("Müller 1/b.txt"), b"b").unwrap();

            // More often than a person has places: a refusal keeps none.
            for _ in 0..3 {
                let refused = person.open("/Müller 1").await.err();
                assert_eq!(refused.is_none(), fits, "{limits:?}: {refused:?}");
                if let Some(refused) = refused {
                    let said = refused.to_string();
                    let limit = format!("at most {entries} files and folders");
                    assert!(said.contains(&limit), "{said}");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_file_that_became_a_folder_comes_whole_or_breaks_the_zip_off() {
        for (entries, fits) in [(2, true), (1, false)] {
            let person = Person::new().await.with_limits(ZipLimits {
                entries,
                ..ZipLimits::default()
            });
            let path = person.root.join("Müller 1/leer/a");
            std::fs::write(&path, b"a file").unwrap();
            let mut zip = person.open("/Müller 1/leer").await.unwrap();
            std::fs::remove_file(&path).unwrap();
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("b.txt"), b"b").unwrap();

            let mut bytes = Vec::new();
            let ended = loop {
                match person.service.next_of_zip(&mut zip).await {
                    Ok(Some(part)) => bytes.extend(part),
                    Ok(None) => break true,
                    Err(_) => break false,
                }
            };

            assert_eq!(ended, fits, "with at most {entries} entries");
            if fits {
                let held = unpacked(&bytes);
                assert_eq!(held.keys().collect::<Vec<_>>(), ["a/", "a/b.txt"]);
            }
        }
    }

    #[tokio::test]
    async fn only_a_folder_that_is_there_comes_as_a_zip() {
        let person = Person::new().await;
        std::fs::write(person.root.join("b.txt"), b"b").unwrap();

        let file = person.open("/b.txt").await.err();
        assert!(
            matches!(
                file,
                Some(FolderZipError::File(FileOperationsError::NotADirectory(_)))
            ),
            "{file:?}"
        );
        let missing = person.open("/c").await.err();
        assert!(
            matches!(
                missing,
                Some(FolderZipError::File(FileOperationsError::NotFound(_)))
            ),
            "{missing:?}"
        );
    }
}
