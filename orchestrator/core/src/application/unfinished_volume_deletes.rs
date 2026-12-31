// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The volume deletes that are not finished, as metrics (zaru ITEM-2003). A
//! storage that keeps refusing a removal leaves the volume in deletion and
//! its files in place, and only a log line says so.

use crate::domain::repository::VolumeRepository;

/// How many volumes are being deleted.
pub const DELETING_METRIC: &str = "aegis_volumes_deleting";
/// How long the oldest of them has been; 0 where there is none.
pub const OLDEST_AGE_METRIC: &str = "aegis_volumes_deleting_oldest_age_seconds";

/// Read both figures and serve them. Every node does this for itself: a node
/// that reported them only while it held the clean-up duty would go on
/// serving its last ones after it lost the duty. Figures that cannot be read
/// stay as they were.
pub async fn report_unfinished_deletes(volumes: &dyn VolumeRepository) {
    match volumes.unfinished_deletes().await {
        Ok(unfinished) => {
            metrics::gauge!(DELETING_METRIC).set(unfinished.count as f64);
            metrics::gauge!(OLDEST_AGE_METRIC).set(unfinished.oldest.as_secs_f64());
        }
        Err(e) => tracing::error!("The unfinished volume deletes could not be counted: {e}"),
    }
}
