// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The id of the volumes' root of a node's local storage (ADR-047, Update of
//! 2026-12-31).
//!
//! On the `local_host` backend the node's volumes lie under [`VOLUMES_ROOT`]
//! below the configured mount point. A directory of that name does not say
//! which disk it lies on, so the root holds a file, [`MARK_FILE`], with an
//! id, and the same id is kept outside the storage ([`StorageRootMarks`]).
//! The node's default storage makes and removes things under the root only
//! while the two agree.
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure Layer
//! - **Purpose:** Knows the volumes' root of the node's local storage by its id

use super::LocalHostStorageProvider;
use crate::domain::repository::RepositoryError;
use anyhow::Context as _;
use async_trait::async_trait;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Where the node's volumes lie, below the mount point.
pub const VOLUMES_ROOT: &str = "aegis/volumes";

/// The file in the volumes' root that holds the root's id.
pub const MARK_FILE: &str = ".aegis-root-id";

/// The command that takes a volumes' root as it is now ([`take_root`]).
pub const TAKE_ROOT_COMMAND: &str = "aegis node take-storage-root";

/// The id of each node's volumes' root, kept outside the storage: one for a
/// node and mount point.
#[async_trait]
pub trait StorageRootMarks: Send + Sync {
    /// The id on record for `node_id` and `mount_point`, if there is one.
    async fn recorded(
        &self,
        node_id: &str,
        mount_point: &str,
    ) -> Result<Option<Uuid>, RepositoryError>;

    /// Put `root_id` on record for `node_id` and `mount_point`, in place of
    /// the one that is there.
    async fn record(
        &self,
        node_id: &str,
        mount_point: &str,
        root_id: Uuid,
    ) -> Result<(), RepositoryError>;
}

/// The volumes' root under `mount_point`.
pub fn volumes_root(mount_point: &Path) -> PathBuf {
    mount_point.join(VOLUMES_ROOT)
}

/// The id the volumes' root under `mount_point` holds: `None` when the root
/// or its mark is not there, or the mark holds no id.
pub fn read_root_id(mount_point: &Path) -> std::io::Result<Option<Uuid>> {
    match std::fs::read_to_string(volumes_root(mount_point).join(MARK_FILE)) {
        Ok(text) => Ok(text.trim().parse().ok()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Take the volumes' root under `mount_point` as it is now, and answer its
/// id: the root is made if it is absent, and it keeps the id it holds or is
/// given a new one. Only a node's first start and [`TAKE_ROOT_COMMAND`] call
/// this; nothing else makes the root.
pub fn take_root(mount_point: &Path) -> std::io::Result<Uuid> {
    let root = volumes_root(mount_point);
    std::fs::create_dir_all(&root)?;
    if let Some(root_id) = read_root_id(mount_point)? {
        return Ok(root_id);
    }
    let root_id = Uuid::new_v4();
    // Written beside its place and moved there once it is whole.
    let part = root.join(format!("{MARK_FILE}.{root_id}.part"));
    std::fs::write(&part, format!("{root_id}\n"))?;
    if let Err(e) = std::fs::rename(&part, root.join(MARK_FILE)) {
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    Ok(root_id)
}

/// What a call under a volumes' root is refused with while the root does not
/// hold the id on record.
pub(super) fn refusal(mount_point: &Path) -> String {
    format!(
        "the volumes' root {} does not hold the id this node has on record for it, so \
         nothing is made or removed under it: mount the disk it lies on, or run \
         `{TAKE_ROOT_COMMAND}` on the node to take the root as it is now, and restart the node",
        volumes_root(mount_point).display()
    )
}

/// The node's default local storage over `mount_point`, as the node starts.
///
/// With an id on record for the node and mount point, the storage is held
/// to it and nothing is made. With none, this is the node's first start on
/// this storage: the root is taken as it is ([`take_root`]) and its id goes
/// on record, so no installation is refused at that start.
pub async fn default_local_storage(
    mount_point: &str,
    node_id: &str,
    marks: &dyn StorageRootMarks,
) -> anyhow::Result<LocalHostStorageProvider> {
    let root = Path::new(mount_point);
    let recorded = marks
        .recorded(node_id, mount_point)
        .await
        .context("Failed to read the id of the volumes' root")?;
    let root_id = match recorded {
        Some(root_id) => {
            if !matches!(read_root_id(root), Ok(Some(found)) if found == root_id) {
                tracing::warn!("{}", refusal(root));
            }
            root_id
        }
        None => {
            let root_id = take_root(root).with_context(|| {
                format!("Failed to set up the volumes' root under {mount_point}")
            })?;
            marks
                .record(node_id, mount_point, root_id)
                .await
                .context("Failed to record the id of the volumes' root")?;
            tracing::info!(
                root = %volumes_root(root).display(),
                %root_id,
                "The volumes' root is taken as it is, and its id is on record"
            );
            root_id
        }
    };
    Ok(LocalHostStorageProvider::with_volumes_root_id(
        mount_point,
        root_id,
    ))
}

/// The ids in memory, for tests.
#[derive(Default)]
pub struct TestStorageRootMarks {
    ids: std::sync::Mutex<std::collections::HashMap<(String, String), Uuid>>,
}

#[async_trait]
impl StorageRootMarks for TestStorageRootMarks {
    async fn recorded(
        &self,
        node_id: &str,
        mount_point: &str,
    ) -> Result<Option<Uuid>, RepositoryError> {
        let ids = self.ids.lock().expect("the ids are not poisoned");
        Ok(ids
            .get(&(node_id.to_string(), mount_point.to_string()))
            .copied())
    }

    async fn record(
        &self,
        node_id: &str,
        mount_point: &str,
        root_id: Uuid,
    ) -> Result<(), RepositoryError> {
        let mut ids = self.ids.lock().expect("the ids are not poisoned");
        ids.insert((node_id.to_string(), mount_point.to_string()), root_id);
        Ok(())
    }
}
