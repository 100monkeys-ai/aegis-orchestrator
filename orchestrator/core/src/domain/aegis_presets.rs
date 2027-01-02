// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The `aegis` presets (P1, least permissions)
//!
//! Every profile governs the `aegis` family: an `aegis.` tool is admitted
//! only by an `aegis` pattern of the profile's allow-list. A person grants
//! them a preset at a time, or one by one, through the profile's own
//! `PATCH /v1/profiles/{id}` from their own session; no tool grants.
//!
//! The orchestrator owns which tools each preset holds. A preset member the
//! person's security context does not admit is simply not offered. No
//! preset holds a tool that reveals a secret, deletes or removes anything,
//! lands or pushes, runs a schedule out of turn, or reads the node's system
//! state: such a tool is granted only by name, never in one click. The
//! `secrets` preset is named in a refusal of its members, but neither
//! offered nor granted in one click either.
//!
//! When a profile refuses an `aegis.` tool, the refusal carries an
//! [`AegisAccess`] beside its sentence, in `error.needs` (Zaru ADR-0070's
//! shape), so a client can offer the grant.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The family every profile governs.
pub const AEGIS_FAMILY: &str = "aegis";

/// `AegisAccess::kind`.
pub const AEGIS_ACCESS_KIND: &str = "aegis_access";

/// One preset: its key, its display name and its members.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AegisPreset {
    pub key: &'static str,
    pub name: &'static str,
    pub tools: &'static [&'static str],
}

/// Every preset, in the order a picker shows them.
pub const PRESETS: &[AegisPreset] = &[
    AegisPreset {
        key: "platform",
        name: "Platform plumbing (read-only)",
        tools: &[
            "aegis.task.status",
            "aegis.task.list",
            "aegis.task.logs",
            "aegis.task.wait",
            "aegis.attachment.read",
            "aegis.execution.file",
            "aegis.git.diff",
            "aegis.git.status",
            "aegis.git.list",
            "aegis.approval.status",
            "aegis.schema.get",
            "aegis.schema.validate",
            "aegis.tools.list",
            "aegis.tools.search",
            "aegis.runtime.list",
            "aegis.agent.list",
            "aegis.agent.search",
            "aegis.agent.export",
            "aegis.agent.versions",
            "aegis.agent.logs",
            "aegis.agent.wait",
            "aegis.workflow.list",
            "aegis.workflow.search",
            "aegis.workflow.export",
            "aegis.workflow.versions",
            "aegis.workflow.logs",
            "aegis.workflow.wait",
            "aegis.workflow.validate",
            "aegis.workflow.status",
            "aegis.workflow.executions.get",
            "aegis.workflow.executions.list",
            "aegis.execute.status",
            "aegis.execute.wait",
            "aegis.goal.status",
            "aegis.schedule.list",
            "aegis.schedule.get",
            "aegis.schedule.runs",
        ],
    },
    AegisPreset {
        key: "authoring",
        name: "Agent and workflow authoring",
        tools: &[
            "aegis.agent.create",
            "aegis.agent.update",
            "aegis.agent.archive",
            "aegis.agent.unarchive",
            "aegis.agent.generate",
            "aegis.workflow.create",
            "aegis.workflow.update",
            "aegis.workflow.archive",
            "aegis.workflow.unarchive",
            "aegis.workflow.generate",
        ],
    },
    AegisPreset {
        key: "run",
        name: "Run and schedule",
        tools: &[
            "aegis.task.execute",
            "aegis.task.cancel",
            "aegis.task.archive",
            "aegis.task.unarchive",
            "aegis.execute.intent",
            "aegis.workflow.run",
            "aegis.workflow.cancel",
            "aegis.workflow.executions.archive",
            "aegis.workflow.executions.unarchive",
            "aegis.workflow.signal",
            "aegis.goal.create",
            "aegis.goal.cancel",
            "aegis.goal.evaluate",
            "aegis.schedule.create",
            "aegis.schedule.update",
            "aegis.schedule.pause",
            "aegis.schedule.resume",
            "aegis.image.generate",
            "aegis.document.render",
        ],
    },
    AegisPreset {
        key: "infrastructure",
        name: "Infrastructure",
        tools: &[
            "aegis.edge.daemon.release",
            "aegis.edge.spoke.list",
            "aegis.edge.spoke.get",
            "aegis.edge.spoke.register",
            "aegis.edge.spoke.bootstrap",
            "aegis.edge.fleet.invoke",
            "aegis.edge.fleet.cancel",
            "aegis.edge.fleet.list",
            "aegis.edge.facts",
            "aegis.edge.ring.list",
            "aegis.edge.ring.get",
            "aegis.edge.ring.declare",
            "aegis.edge.host.update",
            "aegis.edge.host.revoke",
            "aegis.edge.group.create",
            "aegis.edge.group.update",
            "aegis.edge.enrollment.issue",
            "aegis.host_state.list",
            "aegis.host_state.get",
            "aegis.host_state.validate",
            "aegis.host_state.plan",
            "aegis.host_state.create",
            "aegis.host_state.update",
            "aegis.host_state.apply",
            "aegis.host_state.archive",
            "aegis.provider_state.list",
            "aegis.provider_state.get",
            "aegis.provider_state.validate",
            "aegis.provider_state.plan",
            "aegis.provider_state.create",
            "aegis.provider_state.update",
            "aegis.provider_state.apply",
            "aegis.provider_state.archive",
            "aegis.provider_state.provider.list",
            "aegis.provider_state.provider.get",
            "aegis.provider_state.provider.put",
        ],
    },
    AegisPreset {
        key: "secrets",
        name: "Secrets",
        tools: &["aegis.secret.list", "aegis.secret.write"],
    },
];

/// The key of the read-only preset the live `@aegis:plumbing` admits.
pub const PLATFORM_PRESET: &str = "platform";

/// The members of the `platform` preset now.
pub fn platform_members() -> &'static [&'static str] {
    PRESETS
        .iter()
        .find(|preset| preset.key == PLATFORM_PRESET)
        .map(|preset| preset.tools)
        .unwrap_or(&[])
}

/// The tools Carbon Forge's pipeline client calls (ITEM-1268; ADR-140,
/// Update of 2026-12-22): exactly what a profile enabled for Carbon
/// pipelines (`@aegis:carbon-pipelines`) admits of the `aegis` family, read
/// at each call, so changing the set is this one change and every enabled
/// profile follows. The one place the set is written; a client shows it
/// from `available-tools` and never restates it.
///
/// `aegis.workflow.cancel` reaches only a run the calling workload started
/// (ADR-140, Update of 2026-12-23 (2)).
pub const CARBON_PIPELINE_TOOLS: &[&str] = &[
    "aegis.workflow.cancel",
    "aegis.workflow.logs",
    "aegis.workflow.run",
    "aegis.workflow.status",
];

/// The presets a person with no `aegis` entry at all is offered together.
pub const FIRST_TIME_PRESETS: &[&str] = &["platform", "run"];

/// What a refusal's grant is read from: the presets, and the tool
/// catalogue's operator-only marker. [`AegisCatalogue::BUILTIN`] is the
/// orchestrator's own; a test builds its own.
#[derive(Debug, Clone, Copy)]
pub struct AegisCatalogue {
    pub presets: &'static [AegisPreset],
    /// Whether the catalogue marks `tool` operator-only.
    pub is_operator_only: fn(&str) -> bool,
}

impl AegisCatalogue {
    /// The built-in presets and tool catalogue.
    pub const BUILTIN: Self = Self {
        presets: PRESETS,
        is_operator_only: crate::infrastructure::tool_router::ToolRouter::builtin_is_operator_only,
    };

    /// The preset holding `tool`, if any.
    pub fn preset_of(&self, tool: &str) -> Option<&'static str> {
        self.presets
            .iter()
            .find(|preset| preset.tools.contains(&tool))
            .map(|preset| preset.key)
    }

    /// Whether `tool` is granted only by name, never in one click: a tool
    /// the catalogue marks operator-only, a member of the `secrets` preset,
    /// a reveal, a delete or removal, the land or push tools, a schedule's
    /// out-of-turn run, or a system tool.
    pub fn granted_by_name_only(&self, tool: &str) -> bool {
        (self.is_operator_only)(tool)
            || self.preset_of(tool) == Some(SECRETS_PRESET)
            || tool == "aegis.secret.reveal"
            || tool.ends_with(".delete")
            || tool.ends_with(".remove")
            || tool == "aegis.schedule.run_now"
            || tool == "aegis.git.land"
            || tool == "aegis.git.push"
            || tool.starts_with("aegis.system.")
    }
}

/// The preset holding `tool`, if any.
pub fn preset_of(tool: &str) -> Option<&'static str> {
    AegisCatalogue::BUILTIN.preset_of(tool)
}

/// The preset whose members are named in a refusal but never granted in
/// one click.
pub const SECRETS_PRESET: &str = "secrets";

/// Whether the built-in catalogue grants `tool` only by name, never in one
/// click (see [`AegisCatalogue::granted_by_name_only`]).
pub fn granted_by_name_only(tool: &str) -> bool {
    AegisCatalogue::BUILTIN.granted_by_name_only(tool)
}

/// Whether `tool` is of the `aegis` family.
pub fn is_aegis_tool(tool: &str) -> bool {
    tool.strip_prefix("aegis.")
        .is_some_and(|rest| !rest.is_empty())
}

/// The tools an active operator escalation adds beside an API key's profile
/// (AEGIS ADR-140, Update of 2026-12-24): those the operator's context
/// admits and no other context does. A closed list, so a change to a
/// context's configuration never adds to it; every other tool stays the
/// profile's.
pub const ESCALATION_TOOLS: &[&str] = &[
    "aegis.system.config",
    "aegis.system.info",
    "aegis.task.remove",
];

/// Whether an active operator escalation adds `tool` beside a profile.
pub fn added_by_escalation(tool: &str) -> bool {
    ESCALATION_TOOLS.contains(&tool)
}

/// The profile an [`AegisAccess`] names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AegisAccessProfile {
    pub id: Uuid,
    pub name: Option<String>,
}

/// What a client is told when a profile refuses an `aegis.` tool: the tool,
/// the profile, the preset holding it, and whether one click grants it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AegisAccess {
    /// Always [`AEGIS_ACCESS_KIND`].
    pub kind: String,
    pub tool: String,
    pub profile: AegisAccessProfile,
    /// The preset's key, `null` for a tool no preset holds.
    pub preset: Option<String>,
    /// Whether granting the preset grants the tool: false when `preset` is
    /// null, and for a tool granted only by name (an operator-only tool, a
    /// `secrets` member, a reveal, a delete or removal, or a system tool).
    pub one_click: bool,
    /// Present, `true`, when the profile has no `aegis` entry at all.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub first_time: bool,
    /// The presets the grant offers, in order.
    pub suggested_presets: Vec<String>,
}

impl AegisAccess {
    /// The access a refusal of `tool` by the profile `id` (named `name`)
    /// offers; `first_time` when its list has no `aegis` entry.
    pub fn new(tool: &str, id: Uuid, name: Option<String>, first_time: bool) -> Self {
        Self::from_catalogue(&AegisCatalogue::BUILTIN, tool, id, name, first_time)
    }

    /// [`AegisAccess::new`] read from `catalogue`.
    pub fn from_catalogue(
        catalogue: &AegisCatalogue,
        tool: &str,
        id: Uuid,
        name: Option<String>,
        first_time: bool,
    ) -> Self {
        let preset = catalogue.preset_of(tool);
        let one_click = preset.is_some() && !catalogue.granted_by_name_only(tool);
        let mut suggested: Vec<String> = Vec::new();
        if first_time {
            suggested.extend(FIRST_TIME_PRESETS.iter().map(|key| key.to_string()));
        }
        if let Some(key) = preset.filter(|_| one_click) {
            if !suggested.iter().any(|have| have == key) {
                suggested.push(key.to_string());
            }
        }
        Self {
            kind: AEGIS_ACCESS_KIND.to_string(),
            tool: tool.to_string(),
            profile: AegisAccessProfile { id, name },
            preset: preset.map(str::to_string),
            one_click,
            first_time,
            suggested_presets: suggested,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::tool_router::ToolRouter;

    /// The five presets, by key and display name.
    #[test]
    fn the_presets_are_named() {
        let named: Vec<(&str, &str)> = PRESETS.iter().map(|p| (p.key, p.name)).collect();
        assert_eq!(
            named,
            vec![
                ("platform", "Platform plumbing (read-only)"),
                ("authoring", "Agent and workflow authoring"),
                ("run", "Run and schedule"),
                ("infrastructure", "Infrastructure"),
                ("secrets", "Secrets"),
            ]
        );
        assert_eq!(FIRST_TIME_PRESETS, &["platform", "run"]);
        assert_eq!(preset_of("aegis.task.list"), Some("platform"));
        assert_eq!(preset_of("aegis.workflow.create"), Some("authoring"));
        assert_eq!(preset_of("aegis.task.execute"), Some("run"));
        assert_eq!(preset_of("aegis.host_state.apply"), Some("infrastructure"));
        assert_eq!(preset_of("aegis.secret.write"), Some("secrets"));
        assert_eq!(preset_of("aegis.secret.reveal"), None);
    }

    /// The tools an escalation adds are built-in tools no preset holds, and
    /// every operator-only one is among them.
    #[test]
    fn an_escalation_adds_every_operator_only_tool_and_no_preset_member() {
        let catalogue: Vec<String> = ToolRouter::builtin_dispatchers()
            .into_iter()
            .map(|d| d.name)
            .collect();
        for tool in ESCALATION_TOOLS {
            assert!(
                catalogue.iter().any(|name| name == tool),
                "{tool} is not a built-in tool"
            );
            assert_eq!(preset_of(tool), None, "{tool} is in a preset");
        }
        let left_out: Vec<&String> = catalogue
            .iter()
            .filter(|tool| ToolRouter::builtin_is_operator_only(tool))
            .filter(|tool| !added_by_escalation(tool))
            .collect();
        assert!(
            left_out.is_empty(),
            "operator-only tools an escalation does not add: {left_out:?}"
        );
    }

    /// No preset holds a reveal, a delete or removal, the land or push
    /// tools, a schedule's out-of-turn run, or the node's system tools; a
    /// member is held by one preset only, and is a real built-in tool.
    #[test]
    fn no_preset_holds_a_forbidden_tool() {
        let catalogue: Vec<String> = ToolRouter::builtin_dispatchers()
            .into_iter()
            .map(|d| d.name)
            .collect();
        let mut wrong = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for preset in PRESETS {
            for tool in preset.tools {
                let forbidden = *tool == "aegis.secret.reveal"
                    || tool.ends_with(".delete")
                    || *tool == "aegis.edge.ring.delete"
                    || *tool == "aegis.task.remove"
                    || *tool == "aegis.schedule.run_now"
                    || *tool == "aegis.git.land"
                    || *tool == "aegis.git.push"
                    || tool.starts_with("aegis.system.");
                if forbidden {
                    wrong.push(format!("{}: {tool} is forbidden", preset.key));
                }
                if !seen.insert(*tool) {
                    wrong.push(format!("{}: {tool} is in two presets", preset.key));
                }
                if !catalogue.iter().any(|name| name == tool) {
                    wrong.push(format!("{}: {tool} is not a built-in tool", preset.key));
                }
            }
        }
        assert!(
            PRESETS.len() == 5 && wrong.is_empty(),
            "the presets are wrong: {wrong:?}"
        );
    }

    /// Only a read-only tool may be in `platform` (the live
    /// `@aegis:plumbing` admits it unseen): every member is marked
    /// read-only on its definition, and none reveals, deletes or is a
    /// system tool. Adding a tool not marked read-only fails here.
    #[test]
    fn every_platform_member_is_read_only() {
        let platform = PRESETS
            .iter()
            .find(|p| p.key == "platform")
            .expect("the platform preset");
        let wrong: Vec<&str> = platform
            .tools
            .iter()
            .copied()
            .filter(|tool| {
                !ToolRouter::builtin_is_read_only(tool)
                    || *tool == "aegis.secret.reveal"
                    || tool.ends_with(".delete")
                    || tool.starts_with("aegis.system.")
            })
            .collect();
        assert!(
            wrong.is_empty(),
            "platform members not marked read-only, or forbidden: {wrong:?}"
        );
    }

    /// A grant comes only from the person's own session, through the
    /// profile's PATCH: no built-in tool changes a profile.
    #[test]
    fn no_tool_grants_a_profile_its_tools() {
        let granting: Vec<String> = ToolRouter::builtin_dispatchers()
            .into_iter()
            .map(|d| d.name)
            .filter(|name| name.contains("profile") || name.contains("grant"))
            .collect();
        assert!(
            granting.is_empty(),
            "built-in tools that could change a profile: {granting:?}"
        );
    }

    /// One click grants a preset's tool; a tool no preset holds is offered
    /// by name only. A profile with no `aegis` entry is offered platform
    /// and run together, with the tool's own preset.
    #[test]
    fn the_access_offers_the_tools_preset() {
        let id = Uuid::new_v4();
        let run = AegisAccess::new("aegis.task.execute", id, Some("Ops".into()), false);
        assert_eq!(
            (
                run.preset.as_deref(),
                run.one_click,
                run.first_time,
                run.suggested_presets.clone()
            ),
            (Some("run"), true, false, vec!["run".to_string()])
        );
        let reveal = AegisAccess::new("aegis.secret.reveal", id, None, false);
        assert_eq!(
            (reveal.preset, reveal.one_click, reveal.suggested_presets),
            (None, false, Vec::<String>::new())
        );
        let first = AegisAccess::new("aegis.host_state.apply", id, None, true);
        assert_eq!(
            (first.first_time, first.suggested_presets),
            (
                true,
                vec![
                    "platform".to_string(),
                    "run".to_string(),
                    "infrastructure".to_string()
                ]
            )
        );
        let json =
            serde_json::to_value(AegisAccess::new("aegis.task.list", id, None, false)).unwrap();
        assert!(json.get("first_time").is_none(), "{json}");
        assert_eq!(json["kind"], "aegis_access");
    }

    /// A refused secrets tool names its preset but is never one click,
    /// and `secrets` is never suggested; a profile with no `aegis` entry
    /// is still offered platform and run.
    #[test]
    fn a_secrets_tool_is_never_one_click() {
        let id = Uuid::new_v4();
        for tool in ["aegis.secret.write", "aegis.secret.list"] {
            let access = AegisAccess::new(tool, id, None, false);
            assert_eq!(
                (
                    access.preset.as_deref(),
                    access.one_click,
                    access.suggested_presets
                ),
                (Some("secrets"), false, Vec::<String>::new()),
                "{tool}"
            );
            let first = AegisAccess::new(tool, id, None, true);
            assert_eq!(
                (first.one_click, first.suggested_presets),
                (false, vec!["platform".to_string(), "run".to_string()]),
                "{tool}"
            );
        }
    }

    /// A tool outside the exclusions still answers one click, with its
    /// preset.
    #[test]
    fn a_workflow_run_is_one_click() {
        let access = AegisAccess::new("aegis.workflow.run", Uuid::new_v4(), None, false);
        assert_eq!(
            (
                access.preset.as_deref(),
                access.one_click,
                access.suggested_presets
            ),
            (Some("run"), true, vec!["run".to_string()])
        );
    }

    /// Over every built-in `aegis` tool: a tool of the `secrets` preset, a
    /// reveal, a delete or removal, or a system tool never answers one
    /// click, and `secrets` is never suggested.
    #[test]
    fn no_excluded_tool_is_ever_one_click() {
        let id = Uuid::new_v4();
        let mut wrong = Vec::new();
        let mut checked = 0;
        for tool in ToolRouter::builtin_dispatchers()
            .into_iter()
            .map(|d| d.name)
            .filter(|name| is_aegis_tool(name))
        {
            let excluded = preset_of(&tool) == Some("secrets")
                || ToolRouter::builtin_is_operator_only(&tool)
                || tool == "aegis.secret.reveal"
                || tool.ends_with(".delete")
                || tool.ends_with(".remove")
                || tool == "aegis.edge.ring.delete"
                || tool == "aegis.task.remove"
                || tool.starts_with("aegis.system.");
            for first_time in [false, true] {
                let access = AegisAccess::new(&tool, id, None, first_time);
                if access.suggested_presets.iter().any(|p| p == "secrets") {
                    wrong.push(format!("{tool}: suggests secrets"));
                }
                if excluded {
                    checked += 1;
                    if access.one_click {
                        wrong.push(format!("{tool}: one click"));
                    }
                }
            }
        }
        assert!(checked > 0, "no excluded tool in the catalogue");
        assert!(wrong.is_empty(), "excluded tools offered: {wrong:?}");
    }

    /// The fleet's dispatch and cancel are one click from the
    /// `infrastructure` preset, like the fleet's read-only listing: the
    /// catalogue does not mark them operator-only.
    #[test]
    fn fleet_invoke_and_cancel_are_one_click() {
        let id = Uuid::new_v4();
        for tool in [
            "aegis.edge.fleet.invoke",
            "aegis.edge.fleet.cancel",
            "aegis.edge.fleet.list",
        ] {
            let access = AegisAccess::new(tool, id, None, false);
            assert_eq!(
                (
                    access.preset.as_deref(),
                    access.one_click,
                    access.suggested_presets
                ),
                (
                    Some("infrastructure"),
                    true,
                    vec!["infrastructure".to_string()]
                ),
                "{tool} did not answer one click"
            );
        }
    }

    /// A test catalogue whose `ops` preset holds an operator-only tool and
    /// an ordinary one; no name rule matches either.
    const TEST_PRESETS: &[AegisPreset] = &[AegisPreset {
        key: "ops",
        name: "Operations",
        tools: &["aegis.ops.console", "aegis.ops.status"],
    }];

    fn test_operator_only(tool: &str) -> bool {
        tool == "aegis.ops.console"
    }

    const TEST_CATALOGUE: AegisCatalogue = AegisCatalogue {
        presets: TEST_PRESETS,
        is_operator_only: test_operator_only,
    };

    /// An operator-only tool is never one click, even when a preset holds
    /// it: the catalogue's marker decides, not the presets. Its preset is
    /// reported but not suggested; the preset's other tool stays one click.
    #[test]
    fn an_operator_only_tool_in_a_preset_is_never_one_click() {
        let id = Uuid::new_v4();
        let console =
            AegisAccess::from_catalogue(&TEST_CATALOGUE, "aegis.ops.console", id, None, false);
        assert_eq!(
            (
                console.preset.as_deref(),
                console.one_click,
                console.suggested_presets
            ),
            (Some("ops"), false, Vec::<String>::new()),
            "an operator-only tool in a preset answered one click"
        );
        let status =
            AegisAccess::from_catalogue(&TEST_CATALOGUE, "aegis.ops.status", id, None, false);
        assert_eq!(
            (status.preset.as_deref(), status.one_click),
            (Some("ops"), true)
        );
    }
}
