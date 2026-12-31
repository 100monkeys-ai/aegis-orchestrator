// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A gated merge of a pull request (AEGIS ADR-126, ADR-151).
//!
//! `github.merge_pull_request` names a pull request by its number alone, and
//! what the number stands for can change until the merge runs. So before the
//! gate stores the call, the pull request is read with the credential the
//! merge will use, and its title, its branches and what it merges are
//! written into the call: its person reads them, and the approved merge runs
//! only while they stand. GitHub is told the last commit shown
//! (`expectedHeadSha`) and refuses to merge any other.

use serde_json::{json, Map, Value};

use super::gateway::{GatewayActing, CONTEXT_ARGUMENT};
use super::ToolInvocationService;
use crate::application::git_clone_executor::shown_text;
use crate::application::tools::builtin_calendar::CHANGED_SINCE_APPROVED;
use crate::domain::execution::ExecutionId;
use crate::domain::seal_session::SealSessionError;
use crate::domain::tenant::TenantId;

/// The merge, as GitHub's own MCP server names it.
pub(super) const MERGE_TOOL: &str = "github.merge_pull_request";

/// The same server's read of one pull request.
const READ_TOOL: &str = "github.pull_request_read";

/// The merge's own argument for the last commit it may merge.
const HEAD: &str = "expectedHeadSha";

/// The arguments written for the card alone, which the merge does not take.
const CARD_ONLY: [&str; 5] = ["title", "from", "into", "merges", "url"];

/// What must still stand when the approved merge runs. `merges` counts
/// against the branch merged into, which others may move, and is not held.
const HELD: [&str; 4] = ["title", "from", "into", HEAD];

impl ToolInvocationService {
    /// Write the pull request `args` names into `args`, over any words the
    /// caller gave for it. One that cannot be read is refused, so no person
    /// is asked about it.
    pub(super) async fn show_pull_request(
        &self,
        execution_id: ExecutionId,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        security_context: &str,
        args: &mut Value,
    ) -> Result<(), SealSessionError> {
        // With no gateway there is no merge to show: the call is answered
        // after the gate as a tool nothing serves.
        if self.seal_gateway_url.is_none() {
            return Ok(());
        }
        let card = self
            .read_pull_request(execution_id, tenant_id, acting, security_context, args)
            .await?;
        if let Some(map) = args.as_object_mut() {
            map.extend(card);
        }
        Ok(())
    }

    /// Refuse the approved merge in `args` unless the pull request is still
    /// the one its card showed, and leave in `args` only what the merge
    /// takes.
    pub(super) async fn hold_merge_to_its_card(
        &self,
        execution_id: ExecutionId,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        security_context: &str,
        args: &mut Value,
    ) -> Result<(), SealSessionError> {
        let now = self
            .read_pull_request(execution_id, tenant_id, acting, security_context, args)
            .await?;
        if HELD.iter().any(|name| args.get(name) != now.get(*name)) {
            return Err(SealSessionError::InvalidArguments(
                CHANGED_SINCE_APPROVED.to_string(),
            ));
        }
        if let Some(map) = args.as_object_mut() {
            for name in CARD_ONLY {
                map.remove(name);
            }
        }
        Ok(())
    }

    /// The pull request `args` names as GitHub has it now, read with the
    /// binding the merge acts through.
    async fn read_pull_request(
        &self,
        execution_id: ExecutionId,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        security_context: &str,
        args: &Value,
    ) -> Result<Map<String, Value>, SealSessionError> {
        let mut ask = Map::new();
        ask.insert("method".to_string(), json!("get"));
        for name in ["owner", "repo", "pullNumber", CONTEXT_ARGUMENT] {
            if let Some(value) = args.get(name) {
                ask.insert(name.to_string(), value.clone());
            }
        }
        let answer = self
            .invoke_seal_gateway_internal_grpc(
                execution_id,
                READ_TOOL,
                Value::Object(ask),
                tenant_id,
                acting,
                security_context,
            )
            .await?;
        card(args, &answer).map_err(|why| {
            SealSessionError::InvalidArguments(format!(
                "the pull request could not be read, so nothing was merged: {why}"
            ))
        })
    }
}

/// The card's arguments from `answer`, the read's `tools/call` result: the
/// title, the branch merged (with its repository when that is not the one
/// `args` names), the branch merged into, what is merged, its page, and its
/// last commit. `Err` says why there are none.
fn card(args: &Value, answer: &Value) -> Result<Map<String, Value>, String> {
    let text = answer.pointer("/content/0/text").and_then(Value::as_str);
    if answer.get("isError").and_then(Value::as_bool) == Some(true) {
        return Err(text.unwrap_or("GitHub refused the request").to_string());
    }
    let read: Value = text
        .and_then(|text| serde_json::from_str(text).ok())
        .ok_or("GitHub answered no pull request")?;
    let said = |at: &str| {
        read.pointer(at)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("GitHub's answer names no {at}"))
    };
    let (title, branch, head) = (said("/title")?, said("/head/ref")?, said("/head/sha")?);
    let into = said("/base/ref")?;

    let named = |name: &str| args.get(name).and_then(Value::as_str).unwrap_or_default();
    let repository = format!("{}/{}", named("owner"), named("repo"));
    let from = match said("/head/repo/full_name") {
        Ok(other) if !other.eq_ignore_ascii_case(&repository) => format!("{other}:{branch}"),
        _ => branch.to_string(),
    };
    let mut merges: Vec<String> = [
        ("commits", "commits"),
        ("changed files", "changed_files"),
        ("lines added", "additions"),
        ("lines removed", "deletions"),
    ]
    .iter()
    .filter_map(|(what, field)| Some(format!("{what}: {}", read.get(field)?.as_u64()?)))
    .collect();
    merges.push(format!("last commit: {head}"));

    let mut card = Map::new();
    card.insert("title".to_string(), json!(shown_text(title)));
    card.insert("from".to_string(), json!(shown_text(&from)));
    card.insert("into".to_string(), json!(shown_text(into)));
    card.insert("merges".to_string(), json!(merges.join(", ")));
    card.insert(
        "url".to_string(),
        json!(said("/html_url").unwrap_or_default()),
    );
    card.insert(HEAD.to_string(), json!(head));
    Ok(card)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A branch of another repository is shown with it: `main` of a fork is
    /// not `main` of the repository merged into.
    #[test]
    fn a_forks_branch_is_shown_with_its_repository() {
        let args = json!({"owner": "acme", "repo": "app", "pullNumber": 7});
        let read = json!({
            "title": "A change",
            "head": {"ref": "main", "sha": "a", "repo": {"full_name": "someone/app"}},
            "base": {"ref": "main"},
        });
        let answer = json!({"content": [{"type": "text", "text": read.to_string()}]});
        let card = card(&args, &answer).unwrap();
        assert_eq!(card["from"], json!("someone/app:main"));
        assert_eq!(card["into"], json!("main"));
        assert_eq!(card["merges"], json!("last commit: a"));
    }

    /// Whoever opened the pull request chose its title and its branch's
    /// name: the card shows both without control and direction characters.
    #[test]
    fn a_title_is_shown_without_control_and_direction_characters() {
        let read = json!({
            "title": "Fix\u{202e} the\u{1b} bug",
            "head": {"ref": "fi\u{2066}x", "sha": "a"},
            "base": {"ref": "main"},
        });
        let answer = json!({"content": [{"type": "text", "text": read.to_string()}]});
        let card = card(&json!({}), &answer).unwrap();
        assert_eq!(card["title"], json!("Fix the bug"));
        assert_eq!(card["from"], json!("fix"));
    }

    /// An answer that leaves out what a person must see gives no card.
    #[test]
    fn an_answer_without_a_last_commit_gives_no_card() {
        let read = json!({"title": "A change", "head": {"ref": "x"}, "base": {"ref": "main"}});
        let answer = json!({"content": [{"type": "text", "text": read.to_string()}]});
        assert_eq!(
            card(&json!({}), &answer).unwrap_err(),
            "GitHub's answer names no /head/sha"
        );
    }
}
