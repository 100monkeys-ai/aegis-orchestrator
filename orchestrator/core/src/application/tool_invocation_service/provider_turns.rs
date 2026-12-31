// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A provider state's plan or apply, one apply at a time (ADR-157 E3).

use serde_json::Value;

use super::gateway::GatewayActing;
use super::ToolInvocationService;
use crate::application::provider_apply_holds::ApplyName;
use crate::domain::provider_registration::{ProviderCall, ProviderRegistration};
use crate::domain::shared_kernel::TenantId;

impl ToolInvocationService {
    /// [`Self::provider_state_report`], which an apply runs only while it
    /// holds `server` for `tenant`. A plan changes nothing and waits for
    /// nobody.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn provider_state_in_turn(
        &self,
        execution: uuid::Uuid,
        tenant: &TenantId,
        acting: &GatewayActing,
        name: &str,
        version: i32,
        server: &str,
        own: Option<&ProviderRegistration>,
        calls: Vec<(String, ProviderCall)>,
        check: bool,
        approved: Option<&Value>,
    ) -> Value {
        let work = self.provider_state_report(
            execution, tenant, acting, name, version, server, own, calls, check, approved,
        );
        match self.provider_state_service.as_ref() {
            Some(service) if !check => {
                let apply = ApplyName {
                    id: uuid::Uuid::new_v4(),
                    state: name.to_string(),
                    version,
                };
                service.in_turn(tenant, server, &apply, work).await
            }
            _ => work.await,
        }
    }
}
