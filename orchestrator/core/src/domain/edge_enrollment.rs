// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Who had an edge enrollment token issued: each issue names the person or
//! run that asked, the workspace the machine joins and the door the request
//! came by, so that a workspace can tell where each of its machines is from.
//! The token itself is never part of the record.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::domain::shared_kernel::TenantId;

/// `admin_audit_log.action` of an issue.
pub const ENROLLMENT_ISSUE_ACTION: &str = "edge.enrollment_token.issue";

/// The door of a request made with a bearer token. A request the
/// orchestrator attests names its own: `seal_session` or `workflow_run`.
pub const BEARER_DOOR: &str = "bearer_token";

/// One enrollment token, as issued.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollmentIssue {
    /// The caller's subject, or `execution:<id>` for a run.
    pub issued_by: String,
    pub door: String,
    /// The session's execution or the run, when the orchestrator attests it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// The name asked for: the enrolled machine's display name.
    pub machine_name: String,
    pub issued_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

/// Where issues are recorded, and read back by the workspace they are of.
#[async_trait]
pub trait EnrollmentIssueLog: Send + Sync {
    async fn record(&self, tenant: &TenantId, issue: &EnrollmentIssue) -> anyhow::Result<()>;

    /// `tenant`'s latest `limit` issues, newest first.
    async fn list(&self, tenant: &TenantId, limit: i64) -> anyhow::Result<Vec<EnrollmentIssue>>;
}
