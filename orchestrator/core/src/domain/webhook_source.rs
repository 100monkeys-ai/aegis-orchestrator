// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Webhook sources (ADR-157 D4): a tenant's registered sender of signed
//! deliveries (GitHub, GitLab, Forgejo, any sender of a signed payload) and
//! the workflow a delivery starts.
//!
//! A delivery reaches `POST /v1/webhooks/{name}`. It is verified with the
//! source's secret, which AEGIS generates and keeps in the tenant's own
//! secret store, and accepted once. A delivery whose event the source does
//! not take is acknowledged and starts nothing. Otherwise the source's
//! `inputs` map the payload to the workflow's input, each a JSON pointer
//! into the delivery. A source only asks for a run: every credential the run
//! needs is the workflow's own.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A source as a tenant declares it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WebhookSourceSpec {
    /// The workflow a delivery starts, by name.
    pub workflow: String,
    /// The events the source takes, read from the header `event_header`
    /// names (default `X-GitHub-Event`). Empty takes every event.
    #[serde(default)]
    pub events: Vec<String>,
    #[serde(default = "default_event_header")]
    pub event_header: String,
    /// Conditions on the payload, each a JSON pointer and the string it must
    /// equal, or, ending in `*`, begin with (`sha-*`). Every condition must
    /// hold.
    #[serde(default)]
    pub when: BTreeMap<String, String>,
    /// The workflow's input. A string starting with `/` is a JSON pointer
    /// into the payload; an object or a list is built the same way, member
    /// by member; any other value is taken as it is. So a source can
    /// dispatch the run with its repository at the delivered commit:
    /// `repositories: [{ url: "/repository/clone_url", ref: "/workflow_run/head_sha" }]`.
    #[serde(default)]
    pub inputs: BTreeMap<String, Value>,
    /// The source signs `"<ts>.<body>"` and sends `X-Aegis-Timestamp: <ts>`;
    /// a delivery with no timestamp, or one more than five minutes off, is
    /// refused (aegis-architecture ITEM-14). Off unless the source turns it
    /// on, so a sender that signs the body alone keeps working.
    #[serde(default)]
    pub signed_timestamp: bool,
    /// What the source is for, in its owner's words; its name is its
    /// label. Kept with surrounding space removed; a blank note is none.
    #[serde(
        default,
        deserialize_with = "trimmed_note",
        skip_serializing_if = "Option::is_none"
    )]
    pub note: Option<String>,
}

/// The most characters a source's note holds.
pub const NOTE_MAX_CHARS: usize = 200;

fn trimmed_note<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let raw: Option<String> = Option::deserialize(d)?;
    Ok(raw
        .map(|note| note.trim().to_string())
        .filter(|note| !note.is_empty()))
}

fn default_event_header() -> String {
    "X-GitHub-Event".to_string()
}

/// One registered source.
#[derive(Debug, Clone, Serialize)]
pub struct WebhookSource {
    pub tenant_id: crate::domain::shared_kernel::TenantId,
    pub name: String,
    pub spec: WebhookSourceSpec,
    /// Who a delivery's run acts as: the person who registered the source,
    /// as a schedule's owner (its approvals are theirs).
    pub owner: crate::domain::schedule::ScheduleOwner,
    pub created_by: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// The place its secret is kept at. A new registration and a new owner
    /// each get a new one, never used before. `None`: stored before
    /// migration 183, with its secret at the source's name.
    #[serde(skip_serializing)]
    pub secret_id: Option<uuid::Uuid>,
}

/// What a delivery asks for.
#[derive(Debug, Clone, PartialEq)]
pub enum Delivery {
    /// Start `workflow` with `input`.
    Start { workflow: String, input: Value },
    /// The source does not take this delivery: the sentence says why.
    Ignored(String),
}

/// A source's name, as it appears in `/v1/webhooks/{name}`: 1-63 lowercase
/// letters, digits and '-', starting with a letter or digit.
pub fn name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn pointer_ok(p: &str) -> bool {
    p.is_empty() || p.starts_with('/')
}

impl WebhookSourceSpec {
    /// Every problem with a source, or none.
    pub fn problems(&self, name: &str) -> Vec<String> {
        let mut p = Vec::new();
        if !name_ok(name) {
            p.push(format!(
                "name {name:?} must be 1-63 lowercase letters, digits or '-', starting with a letter or digit"
            ));
        }
        if self.workflow.trim().is_empty() {
            p.push("workflow must name the workflow a delivery starts".into());
        }
        if self.event_header.trim().is_empty() {
            p.push("event_header must name a header".into());
        }
        for pointer in self.when.keys() {
            if !pointer_ok(pointer) {
                p.push(format!(
                    "when: {pointer:?} must be a JSON pointer (\"/a/b\")"
                ));
            }
        }
        if self.inputs.keys().any(String::is_empty) {
            p.push("inputs: a key is empty".into());
        }
        if self
            .note
            .as_deref()
            .is_some_and(|note| note.chars().count() > NOTE_MAX_CHARS)
        {
            p.push(format!("note must be at most {NOTE_MAX_CHARS} characters"));
        }
        p
    }

    /// What the source is for, when its owner said.
    pub fn note(&self) -> Option<&str> {
        self.note.as_deref()
    }

    /// What a delivery with `headers` (lowercased names) and `payload` asks
    /// for.
    pub fn delivery(&self, headers: &BTreeMap<String, String>, payload: &Value) -> Delivery {
        if !self.events.is_empty() {
            let event = headers
                .get(&self.event_header.to_ascii_lowercase())
                .map(String::as_str)
                .unwrap_or("");
            if !self.events.iter().any(|e| e == event) {
                return Delivery::Ignored(format!(
                    "event {event:?} is not one of {}",
                    self.events.join(", ")
                ));
            }
        }
        for (pointer, want) in &self.when {
            let have = payload.pointer(pointer).map(text_of);
            let holds = match (have.as_deref(), want.strip_suffix('*')) {
                (Some(h), Some(prefix)) => h.starts_with(prefix),
                (Some(h), None) => h == want,
                (None, _) => false,
            };
            if !holds {
                return Delivery::Ignored(format!(
                    "{pointer} is {}, not {want:?}",
                    have.map(|h| format!("{h:?}"))
                        .unwrap_or_else(|| "absent".into())
                ));
            }
        }
        let mut input = serde_json::Map::new();
        for (key, template) in &self.inputs {
            match build(template, payload) {
                Ok(v) => {
                    input.insert(key.clone(), v);
                }
                Err(pointer) => {
                    return Delivery::Ignored(format!(
                        "the delivery has no {pointer} for the input {key}"
                    ))
                }
            }
        }
        Delivery::Start {
            workflow: self.workflow.clone(),
            input: Value::Object(input),
        }
    }
}

/// `template` with each `/`-string replaced by the payload's value at that
/// pointer; Err names a pointer the payload lacks.
fn build(template: &Value, payload: &Value) -> Result<Value, String> {
    match template {
        Value::String(s) if s.starts_with('/') => {
            payload.pointer(s).cloned().ok_or_else(|| s.clone())
        }
        Value::Array(a) => a
            .iter()
            .map(|x| build(x, payload))
            .collect::<Result<_, _>>()
            .map(Value::Array),
        Value::Object(o) => o
            .iter()
            .map(|(k, x)| build(x, payload).map(|v| (k.clone(), v)))
            .collect::<Result<serde_json::Map<_, _>, _>>()
            .map(Value::Object),
        other => Ok(other.clone()),
    }
}

fn text_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

#[async_trait::async_trait]
pub trait WebhookSourceRepository: Send + Sync {
    /// Before a secret is stored for `name` at the new place `secret_id`:
    /// owe its delete from `due` on, so that a secret no row comes to name
    /// does not stay. [`Self::save`] takes the delete back.
    async fn prepare_secret(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        name: &str,
        secret_id: uuid::Uuid,
        due: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), crate::domain::repository::RepositoryError>;
    /// Store `source` over the row as it was `read`, or as a new one. With a
    /// new place for its secret, the delete owed there is taken back and that
    /// of the old secret is owed, in the same transaction. `false`, and
    /// nothing is stored: another registration came first, the source was
    /// deleted, or the new secret is no longer kept.
    async fn save(
        &self,
        source: &WebhookSource,
        read: Option<&WebhookSource>,
    ) -> Result<bool, crate::domain::repository::RepositoryError>;
    async fn get(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        name: &str,
    ) -> Result<Option<WebhookSource>, crate::domain::repository::RepositoryError>;
    async fn list(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
    ) -> Result<Vec<WebhookSource>, crate::domain::repository::RepositoryError>;
    /// Delete the row as `source` was read, and owe the delete of its secret.
    /// `false` when it is gone or has another secret now.
    async fn delete(
        &self,
        source: &WebhookSource,
    ) -> Result<bool, crate::domain::repository::RepositoryError>;
    /// Every tenant that registered a source named `name`.
    async fn tenants_for(
        &self,
        name: &str,
    ) -> Result<
        Vec<crate::domain::shared_kernel::TenantId>,
        crate::domain::repository::RepositoryError,
    >;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn worker_publish() -> WebhookSourceSpec {
        WebhookSourceSpec {
            workflow: "aegis-deploy".into(),
            events: vec!["registry_package".into()],
            event_header: default_event_header(),
            when: BTreeMap::from([("/action".into(), "published".into())]),
            inputs: BTreeMap::from([(
                "image_tag".into(),
                json!("/registry_package/package_version/container_metadata/tag/name"),
            )]),
            signed_timestamp: false,
            note: None,
        }
    }

    fn headers(event: &str) -> BTreeMap<String, String> {
        BTreeMap::from([("x-github-event".into(), event.into())])
    }

    /// aegis-architecture ITEM-14: signed timestamps are a source's own
    /// opt-in, off unless the source turns them on, so a sender that signs
    /// the body alone keeps working.
    #[test]
    fn signed_timestamps_are_off_unless_a_source_turns_them_on() {
        let plain: WebhookSourceSpec = serde_json::from_value(json!({ "workflow": "w" })).unwrap();
        assert!(!plain.signed_timestamp);
        let on: WebhookSourceSpec =
            serde_json::from_value(json!({ "workflow": "w", "signed_timestamp": true })).unwrap();
        assert!(on.signed_timestamp);
        assert_eq!(
            serde_json::to_value(&on).unwrap()["signed_timestamp"],
            json!(true)
        );
    }

    /// ADR-157 D4: an image publish starts the deploy with its tag.
    #[test]
    fn a_publish_starts_the_workflow_with_the_mapped_input() {
        let payload = json!({ "action": "published", "registry_package": { "package_version": {
            "container_metadata": { "tag": { "name": "sha-0180a38" } } } } });
        assert_eq!(
            worker_publish().delivery(&headers("registry_package"), &payload),
            Delivery::Start {
                workflow: "aegis-deploy".into(),
                input: json!({ "image_tag": "sha-0180a38" }),
            }
        );
    }

    /// A `*`-ending condition is a prefix: a sha tag starts the deploy, and
    /// the same build's `latest` does not.
    #[test]
    fn a_prefix_condition_takes_the_sha_tag_and_not_latest() {
        let mut s = worker_publish();
        s.when.insert(
            "/registry_package/package_version/container_metadata/tag/name".into(),
            "sha-*".into(),
        );
        let tagged = |tag: &str| {
            json!({ "action": "published", "registry_package": { "package_version": {
            "container_metadata": { "tag": { "name": tag } } } } })
        };
        assert!(matches!(
            s.delivery(&headers("registry_package"), &tagged("sha-0180a38")),
            Delivery::Start { .. }
        ));
        assert!(matches!(
            s.delivery(&headers("registry_package"), &tagged("latest")),
            Delivery::Ignored(_)
        ));
    }

    /// GitHub's ping, an update, or a payload without the tag starts
    /// nothing.
    #[test]
    fn other_events_and_actions_start_nothing() {
        let s = worker_publish();
        assert!(matches!(
            s.delivery(&headers("ping"), &json!({})),
            Delivery::Ignored(_)
        ));
        assert!(matches!(
            s.delivery(
                &headers("registry_package"),
                &json!({ "action": "updated" })
            ),
            Delivery::Ignored(_)
        ));
        assert!(matches!(
            s.delivery(
                &headers("registry_package"),
                &json!({ "action": "published" })
            ),
            Delivery::Ignored(_)
        ));
    }

    /// A source dispatches the run with its repository at the delivered
    /// commit: an object input built from pointers, with literals kept.
    #[test]
    fn an_input_may_be_built_from_the_payload() {
        let mut s = worker_publish();
        s.events = vec!["workflow_run".into()];
        s.when = BTreeMap::from([("/workflow_run/conclusion".into(), "success".into())]);
        s.inputs = BTreeMap::from([
            (
                "repositories".into(),
                json!([{ "url": "/repository/clone_url", "ref": "/workflow_run/head_sha" }]),
            ),
            ("environment".into(), json!("production")),
        ]);
        let payload = json!({ "workflow_run": { "conclusion": "success", "head_sha": "abc123" },
            "repository": { "clone_url": "https://github.com/o/r.git" } });
        assert_eq!(
            s.delivery(&headers("workflow_run"), &payload),
            Delivery::Start {
                workflow: "aegis-deploy".into(),
                input: json!({ "environment": "production",
                    "repositories": [{ "url": "https://github.com/o/r.git", "ref": "abc123" }] }),
            }
        );
    }

    #[test]
    fn bad_sources_are_refused_with_every_problem() {
        let mut s = worker_publish();
        s.workflow = " ".into();
        s.inputs.insert(String::new(), json!("/x"));
        let p = s.problems("Bad_Name");
        assert!(p.iter().any(|x| x.contains("name")), "{p:?}");
        assert!(p.iter().any(|x| x.contains("workflow")), "{p:?}");
        assert!(p.iter().any(|x| x.contains("a key is empty")), "{p:?}");
        assert!(worker_publish()
            .problems("aegis-temporal-worker")
            .is_empty());
    }
}
