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
/// orchestrator attests names its own: [`OWN_SIGN_IN_DOOR`], `seal_session`
/// or `workflow_run`.
pub const BEARER_DOOR: &str = "bearer_token";

/// The door of a person's request on their own sign-in, at the route of the
/// page that adds an edge host.
pub const OWN_SIGN_IN_DOOR: &str = "own_sign_in";

/// The client Zaru's own pages sign a person in with. A sign-in with any
/// other client, the command line's among them, is not the page's.
pub const ZARU_WEB_CLIENT: &str = "zaru-client";

/// Who had an enrollment token issued, as the signer verified it and signed
/// it into the token. It is not the name typed for the machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenIssuedBy {
    /// The caller's subject, or `execution:<id>` for a run.
    pub caller: String,
    pub door: String,
}

/// The most labels one machine is given.
const LABELS_MAX: usize = 16;

/// The longest a label may be.
const LABEL_LENGTH_MAX: usize = 64;

/// What an owner or admin chose for a machine when they had its token made.
/// It is signed into the token and kept with the enrolled machine.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineChoice {
    /// The machine runs its workspace's builds.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub runs_builds: bool,
    /// What a pipeline picks the machine by. They become its tags.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
}

impl MachineChoice {
    /// The choice, with each label once, or a sentence that says which label
    /// a machine cannot be given.
    pub fn new(runs_builds: bool, mut labels: Vec<String>) -> Result<Self, String> {
        let mut seen = std::collections::HashSet::new();
        labels.retain(|label| seen.insert(label.clone()));
        if labels.len() > LABELS_MAX {
            return Err(format!("A machine takes at most {LABELS_MAX} labels."));
        }
        match labels.iter().find(|label| !is_label(label)) {
            Some(bad) => Err(format!(
                "{bad:?} is not a label: use 1 to {LABEL_LENGTH_MAX} letters, digits, '.', '_', ':', '/' and '-', starting with a letter or a digit."
            )),
            None => Ok(Self {
                runs_builds,
                labels,
            }),
        }
    }

    /// Nothing was chosen.
    pub fn is_none(&self) -> bool {
        !self.runs_builds && self.labels.is_empty()
    }
}

fn is_label(label: &str) -> bool {
    label.len() <= LABEL_LENGTH_MAX
        && label.starts_with(|c: char| c.is_ascii_alphanumeric())
        && label
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._:/-".contains(c))
}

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
    /// What was chosen for the machine.
    #[serde(flatten)]
    pub machine: MachineChoice,
}

/// Where issues are recorded, and read back by the workspace they are of.
#[async_trait]
pub trait EnrollmentIssueLog: Send + Sync {
    async fn record(&self, tenant: &TenantId, issue: &EnrollmentIssue) -> anyhow::Result<()>;

    /// `tenant`'s latest `limit` issues, newest first.
    async fn list(&self, tenant: &TenantId, limit: i64) -> anyhow::Result<Vec<EnrollmentIssue>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(of: &[&str]) -> Vec<String> {
        of.iter().map(|label| label.to_string()).collect()
    }

    #[test]
    fn a_machine_takes_labels_a_pipeline_can_name() {
        let named = labels(&["linux", "gpu:rtx-4090", "team/builds_1.2", "linux"]);
        let choice = MachineChoice::new(true, named).unwrap();
        assert!(choice.runs_builds);
        assert_eq!(
            choice.labels,
            labels(&["linux", "gpu:rtx-4090", "team/builds_1.2"]),
            "each once"
        );
        assert!(MachineChoice::new(false, Vec::new()).unwrap().is_none());
    }

    /// A workspace reads which of its machines' tokens were made for builds,
    /// and with which labels; an issue recorded without either reads as none.
    #[test]
    fn the_record_of_an_issue_names_what_was_chosen_for_the_machine() {
        let mut recorded = serde_json::json!({
            "issued_by": "person-1",
            "door": "own_sign_in",
            "machine_name": "builder-1",
            "issued_at": "2026-12-30T00:00:00Z",
            "expires_at": "2026-12-30T00:05:00Z",
        });
        for chosen in [false, true] {
            if chosen {
                recorded["runs_builds"] = true.into();
                recorded["labels"] = serde_json::json!(["linux"]);
            }
            let issue: EnrollmentIssue = serde_json::from_value(recorded.clone()).unwrap();
            assert_eq!(serde_json::to_value(issue).unwrap(), recorded);
        }
    }

    #[test]
    fn a_label_a_pipeline_could_not_name_is_refused() {
        for bad in ["", "-gpu", "two words", "caf\u{e9}", &"a".repeat(65)] {
            let refused = MachineChoice::new(true, labels(&[bad])).unwrap_err();
            assert!(refused.contains("label"), "{refused}");
        }
        let many = (0..17).map(|n| format!("l{n}")).collect();
        assert!(MachineChoice::new(true, many).is_err());
    }
}
