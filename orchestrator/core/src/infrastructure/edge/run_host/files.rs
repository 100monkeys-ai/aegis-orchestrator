// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The files of a run on its edge host (AEGIS ADR-117, Update of 2026-12-23,
//! item 5; DEC-117 clause 10; zaru ITEM-907).
//!
//! They go from the orchestrator's message straight into a volume of the
//! engine, made for the run: this daemon writes them to no directory of the
//! host, and no container is given one. An engine fills a volume only through
//! a container that has it, so one is made for that, on no network, and is
//! never started. The volume and that container carry the run's label, by
//! which the run's end and the daemon's next start remove them.

use super::{is_ending, owned_directory, RunHost};
use crate::domain::edge_run::RunFiles;
use crate::domain::run_tree::{checkout_digest, verified_files};
use crate::domain::runtime::ContainerStepFile;
use crate::infrastructure::runtime::container_files_archive;
use bollard::models::{ContainerCreateBody, HostConfig, Mount, MountType, VolumeCreateRequest};
use bollard::query_parameters::CreateContainerOptions;
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Where the container that fills the volume has it.
const FILLED_AT: &str = "/tree";

/// The files one run has here.
#[derive(Default)]
pub(super) struct FilesHere {
    /// Held while a part is taken: they are taken one after another.
    filling: tokio::sync::Mutex<Filling>,
    /// The digest of the run's files, once every one of them is in its
    /// volume.
    whole: Mutex<Option<String>>,
}

#[derive(Default)]
struct Filling {
    /// The digest the parts are to come to; `None` before the first part.
    tree: Option<String>,
    /// Each file in the volume: its path, with its git mode and SHA-256.
    placed: BTreeMap<String, (String, String)>,
}

impl RunHost {
    /// Take the files of a run that is here, or a part of them. The first
    /// part begins anew; files that are here whole are not taken again.
    pub async fn take_files(&self, part: RunFiles) -> Result<(), String> {
        let files = verified_files(&part.files)?;
        // The run's end waits for this, and then removes what it made.
        let taking = Taking::of(self, part.run)?;
        let here: Arc<FilesHere> = self.files.lock().entry(part.run).or_default().clone();
        let mut filling = here.filling.lock().await;
        if taking.stop.is_cancelled() {
            return Err(is_ending(part.run));
        }
        let whole = here.whole.lock().clone();
        if let Some(whole) = whole {
            return if whole == part.tree {
                Ok(())
            } else {
                Err("this host has other files for the run".to_string())
            };
        }
        if part.first {
            *filling = Filling::default();
            let made = self.make_tree_volume(part.run).await;
            // The run's end waits only so long, and may have looked for the
            // volume before it was there.
            if taking.stop.is_cancelled() {
                self.remove_tree_volume(part.run).await?;
                return Err(is_ending(part.run));
            }
            made?;
            filling.tree = Some(part.tree.clone());
        } else if filling.tree.as_ref() != Some(&part.tree) {
            return Err("a part of the run's files came without the first one".to_string());
        }
        let filler = filler_name(part.run);
        if !files.is_empty() {
            let files: Vec<ContainerStepFile> = files
                .into_iter()
                .map(|(path, mode, content)| ContainerStepFile {
                    path: format!("/{path}"),
                    content,
                    mode,
                })
                .collect();
            let archive = container_files_archive(&files)?;
            self.upload(&filler, FILLED_AT, archive).await?;
        }
        for file in part.files {
            filling.placed.insert(file.path, (file.mode, file.sha256));
        }
        if !part.last {
            return Ok(());
        }
        let placed = checkout_digest(
            filling
                .placed
                .iter()
                .map(|(path, (mode, sha256))| (path.as_str(), mode.as_str(), sha256.as_str())),
        );
        if placed != part.tree {
            *filling = Filling::default();
            return Err("the parts are not the whole of the run's files".to_string());
        }
        self.remove_container(&filler).await?;
        *here.whole.lock() = Some(part.tree);
        Ok(())
    }

    /// Whether this host received the files of digest `tree` whole for `run`.
    pub(super) fn has_files(&self, run: Uuid, tree: &str) -> bool {
        let here = self.files.lock().get(&run).cloned();
        here.is_some_and(|here| here.whole.lock().as_deref() == Some(tree))
    }

    /// An empty volume for `run`'s files, and the container that fills it.
    /// What an attempt before this one left of them is removed.
    async fn make_tree_volume(&self, run: Uuid) -> Result<(), String> {
        self.remove_tree_volume(run).await?;
        let filler = filler_name(run);
        self.docker
            .create_volume(VolumeCreateRequest {
                name: Some(tree_volume_name(run)),
                labels: Some(self.labels(run)),
                ..Default::default()
            })
            .await
            .map_err(|e| format!("make the volume of the run's files: {e}"))?;
        let body = ContainerCreateBody {
            // An image that is here, and is this daemon's own choice.
            image: Some(self.sidecar_image.clone()),
            // An engine wants one of a container that will never run it.
            cmd: Some(vec!["true".to_string()]),
            labels: Some(self.labels(run)),
            host_config: Some(HostConfig {
                network_mode: Some("none".to_string()),
                privileged: Some(false),
                cap_drop: Some(vec!["ALL".to_string()]),
                security_opt: Some(vec!["no-new-privileges".to_string()]),
                mounts: Some(vec![tree_mount(run, FILLED_AT, false)]),
                ..Default::default()
            }),
            ..Default::default()
        };
        self.docker
            .create_container(
                Some(CreateContainerOptions {
                    name: Some(filler.clone()),
                    platform: String::new(),
                }),
                body,
            )
            .await
            .map_err(|e| format!("make the container that fills it: {e}"))?;
        // Its files are root's, and every user of the run's containers may
        // read them.
        let root = owned_directory(Some("0:0")).map_err(|e| format!("own the volume: {e}"))?;
        self.upload(&filler, FILLED_AT, root).await
    }

    /// Remove the volume of `run`'s files and the container that fills it.
    async fn remove_tree_volume(&self, run: Uuid) -> Result<(), String> {
        self.remove_container(&filler_name(run)).await?;
        self.remove_volume(&tree_volume_name(run)).await
    }
}

/// The mount of `run`'s files at `path`.
pub(super) fn tree_mount(run: Uuid, path: &str, read_only: bool) -> Mount {
    Mount {
        typ: Some(MountType::VOLUME),
        source: Some(tree_volume_name(run)),
        target: Some(path.to_string()),
        read_only: Some(read_only),
        ..Default::default()
    }
}

fn tree_volume_name(run: Uuid) -> String {
    format!("aegis-edge-tree-{}", run.simple())
}

fn filler_name(run: Uuid) -> String {
    format!("aegis-edge-fill-{}", run.simple())
}

/// A part of a run's files on its way into their volume, or a service network
/// that is being made for the run, known to the host among what it runs until
/// this is dropped.
pub(super) struct Taking<'a> {
    host: &'a RunHost,
    id: Uuid,
    /// Cancelled when the run ends.
    pub(super) stop: CancellationToken,
}

impl<'a> Taking<'a> {
    pub(super) fn of(host: &'a RunHost, run: Uuid) -> Result<Self, String> {
        let id = Uuid::new_v4();
        let stop = host.begin(run, id)?;
        Ok(Self { host, id, stop })
    }
}

impl Drop for Taking<'_> {
    fn drop(&mut self) {
        self.host.running.lock().remove(&self.id);
    }
}
