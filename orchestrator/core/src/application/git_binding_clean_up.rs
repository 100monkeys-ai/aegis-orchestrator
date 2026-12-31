// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Clean-up of git repository bindings (BC-7 Storage Gateway, ADR-081)
//!
//! A binding goes with its volume. Where the volume went without it (a
//! removal that stopped on the way, a volume deleted by itself), the lists
//! leave the binding out while it still counts against its owner's limit;
//! [`GitBindingCleanUp`] removes it. It runs beside the clean-up of the
//! volumes, before it, and does not wait for the volume's files.

use std::sync::Arc;

use chrono::Utc;
use tracing::{error, info};

use crate::domain::git_repo::{BindingsOfDeletedVolumes, GitRepoEvent};
use crate::infrastructure::event_bus::EventBus;

/// The most bindings one pass takes up.
const BINDINGS_PER_PASS: i64 = 500;

/// Removes the bindings whose volume is deleted or in deletion.
pub struct GitBindingCleanUp {
    bindings: Arc<dyn BindingsOfDeletedVolumes>,
    event_bus: Arc<EventBus>,
}

impl GitBindingCleanUp {
    pub fn new(bindings: Arc<dyn BindingsOfDeletedVolumes>, event_bus: Arc<EventBus>) -> Self {
        Self {
            bindings,
            event_bus,
        }
    }

    /// One pass; answers how many bindings it removed. Each is taken by
    /// itself, and one that fails is logged and left to the next pass.
    pub async fn run(&self) -> usize {
        let ids = match self.bindings.find(BINDINGS_PER_PASS).await {
            Ok(ids) => ids,
            Err(error) => {
                error!(%error, "the bindings of deleted volumes could not be read");
                return 0;
            }
        };
        let mut removed = 0;
        for id in ids {
            match self.bindings.remove(&id).await {
                Ok(Some(volume_id)) => {
                    removed += 1;
                    info!(binding_id = %id, %volume_id, "removed the binding of a deleted volume");
                    self.event_bus
                        .publish_git_repo_event(GitRepoEvent::BindingDeleted {
                            id,
                            volume_id,
                            deleted_at: Utc::now(),
                            removed_by: None,
                        });
                }
                // Removed meanwhile by somebody else.
                Ok(None) => {}
                Err(error) => {
                    error!(binding_id = %id, %error, "the binding of a deleted volume stays")
                }
            }
        }
        removed
    }
}
