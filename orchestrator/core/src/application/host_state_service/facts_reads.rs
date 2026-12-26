// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! One read of facts at a time for each workspace (ADR-175 D8).
//!
//! A read asks for no approval, so nothing else slows its callers down, and
//! an edge runs one command at a time: reads that pile up would hold back
//! what else its host is asked to do. This node refuses a second read of a
//! workspace until the first has ended. The other members keep their own.

use std::collections::HashSet;

use parking_lot::Mutex;

use crate::domain::shared_kernel::TenantId;

/// The workspaces whose hosts this node reads now.
#[derive(Default)]
pub(super) struct FactsReads(Mutex<HashSet<TenantId>>);

impl FactsReads {
    /// `tenant`'s turn, over when it is dropped; `None` while another read
    /// of the same workspace has it.
    pub(super) fn begin(&self, tenant: &TenantId) -> Option<FactsRead<'_>> {
        self.0.lock().insert(tenant.clone()).then(|| FactsRead {
            reads: self,
            tenant: tenant.clone(),
        })
    }
}

pub(super) struct FactsRead<'a> {
    reads: &'a FactsReads,
    tenant: TenantId,
}

impl Drop for FactsRead<'_> {
    fn drop(&mut self) {
        self.reads.0.lock().remove(&self.tenant);
    }
}
