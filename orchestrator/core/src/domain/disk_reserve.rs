// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The disk space a server keeps free of workflow steps
//!
//! Steps write to the disk of the server they run on, which production uses
//! too. A node may name an amount that stays free
//! (`spec.node.resources.disk_reserve_gb`). While less is free, no new step
//! goes there, an image pull for a step ends, and the step that holds the most
//! is stopped when the space goes on falling.
//!
//! A figure that cannot be read, or cannot be true, does none of this.

use std::sync::Arc;

/// What a disk holds in all, and what a program may still write to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Space {
    pub total: u64,
    pub available: u64,
}

/// The disk that steps write to.
pub trait DiskSpace: Send + Sync {
    /// `None` when it cannot be read.
    fn space(&self) -> Option<Space>;
}

/// The amount a server keeps free on the disk its steps write to.
pub struct DiskReserve {
    keeps: u64,
    disk: Arc<dyn DiskSpace>,
}

impl DiskReserve {
    pub fn new(keeps: u64, disk: Arc<dyn DiskSpace>) -> Self {
        Self { keeps, disk }
    }

    /// The bytes free now; `None` when the disk's figures are missing or
    /// cannot be true, or when the whole disk is no larger than the reserve.
    pub fn available(&self) -> Option<u64> {
        let space = self.disk.space()?;
        (space.total > self.keeps && space.available <= space.total).then_some(space.available)
    }

    /// Whether `available` is less than the reserve.
    pub fn is_used(&self, available: u64) -> bool {
        available < self.keeps
    }

    /// Whether `available` is enough to take steps again: a tenth more than
    /// the reserve, so that a server at its edge does not change its answer
    /// at every look.
    pub fn is_free_again(&self, available: u64) -> bool {
        available >= self.keeps.saturating_add(self.keeps / 10)
    }

    /// Whether the reserve is used at this moment, as far as is known.
    pub fn is_used_now(&self) -> bool {
        self.available().is_some_and(|free| self.is_used(free))
    }
}

/// What a step that was stopped is told. `by_a_service`: one of its services
/// held the most, `holds` bytes, and not the step itself. It names no cause,
/// since another program may have filled the disk.
pub fn stopped_sentence(by_a_service: bool, holds: u64) -> String {
    let who = if by_a_service {
        "one of its services"
    } else {
        "it"
    };
    format!(
        "aegis: the server this step ran on was low on disk space, so AEGIS stopped the step. \
         Of the steps there, {who} held the most in its own files, about {:.1} GiB. Something \
         else on that server may have used the space. Run it again, or have it write less.",
        holds as f64 / 1_073_741_824.0
    )
}

/// The failure of an image pull that would use the reserve.
pub fn no_space_for_pull_sentence(image: &str) -> String {
    format!(
        "Image {image} was not pulled: the server is low on disk space. Run it again later, or use a smaller image."
    )
}
