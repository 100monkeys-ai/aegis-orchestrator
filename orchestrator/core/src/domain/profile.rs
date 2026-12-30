// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Profiles (AEGIS ADR-140 D1, D2, D4, D5, D11)
//!
//! A profile is a person's own named set of their credential bindings, any
//! number of any kinds, with an allow-list of tool patterns that can only
//! narrow what the deployment's security context admits, and optional
//! defaults (a repository, a Carbon Forge workspace, instructions).
//!
//! Names (D11): "profile" is this object. "Security context" keeps meaning
//! the deployment's named policy (`zaru-free`, ...) and "contexts" the
//! per-server map of chosen bindings a run carries; a profile is neither.
//! The command line's login profiles (`cli/src/auth/profile.rs`) are another
//! thing and never reach a run.
//!
//! D5: a run, a conversation or a schedule that carries raw bindings (the
//! `contexts` map) carries no profile, and no profile check runs for it.
//!
//! There is no All (P1, least permissions): a profile's empty allow-list
//! admits nothing it governs, and the server refuses to save one unless the
//! person confirms it (`confirm_none`). Every profile governs the `aegis`
//! family, whose tools are admitted by exact name only.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::credential::CredentialBindingId;
use crate::domain::repository::RepositoryError;
use crate::domain::tenant::TenantId;

/// The longest profile name, in characters after trimming (D1).
pub const NAME_MAX_CHARS: usize = 64;
/// The longest `instructions`, in characters (D1).
pub const INSTRUCTIONS_MAX_CHARS: usize = 4_000;
/// The longest `notes_workspace` id or slug, in characters.
pub const NOTES_WORKSPACE_MAX_CHARS: usize = 128;

/// The refusal of a name out of range.
pub const NAME_REFUSAL: &str = "'name' must be 1 to 64 characters.";
/// The refusal of a name the owner already gave another profile.
pub const NAME_TAKEN_REFUSAL: &str =
    "You already have a profile with this name; choose another name.";
/// The refusal of `instructions` that are too long.
pub const INSTRUCTIONS_REFUSAL: &str = "'instructions' must be at most 4,000 characters.";
/// The refusal of a `notes_workspace` out of range.
pub const NOTES_WORKSPACE_REFUSAL: &str =
    "'notes_workspace' must be a Carbon Forge workspace id or slug of 1 to 128 characters.";
/// The refusal of a `repository` that is not one of the owner's.
pub const REPOSITORY_REFUSAL: &str = "'repository' must be the id of one of your repositories.";
/// The refusal of a `bindings` that is not a list of ids.
pub const BINDINGS_SHAPE_REFUSAL: &str = "'bindings' must be a list of your connection ids.";
/// The refusal of a binding listed twice.
pub const BINDINGS_DUPLICATE_REFUSAL: &str = "A connection appears more than once in 'bindings'.";
/// The refusal of a `tools` that is not a list of strings.
pub const TOOLS_SHAPE_REFUSAL: &str = "'tools' must be a list of tool names or families.";
/// The refusal of anyone but a person (an operator, a service account).
pub const PERSON_REFUSAL: &str =
    "Profiles belong to the person who made them; only that person can read or change them.";
/// The answer of a node with no profile store.
pub const UNAVAILABLE_REFUSAL: &str = "Profiles are not available on this node.";

/// The refusal of a create or change that leaves a profile's `tools`
/// empty without `confirm_none`: an empty list allows nothing.
pub const EMPTY_TOOLS_REFUSAL: &str =
    "A profile with no tools allows nothing. Choose its tools, or send \
     'confirm_none': true to keep it allowing nothing.";
/// The refusal of a top-level `*`: no profile allows every tool.
pub const EVERY_TOOL_REFUSAL: &str =
    "A profile cannot allow every tool. Choose its tools one by one, or \
     a connection's tools as <family>.*";

/// What an empty allow-list admits, as the profile routes say it (P1): a
/// client tells this server from one where the empty list meant every tool.
pub const EMPTY_MEANS: &str = "none";

/// A live preset a profile may hold: every aegis tool of the `platform`
/// preset, now and later.
pub const LIVE_PLUMBING: &str = "@aegis:plumbing";

/// The live entry of a profile enabled for Carbon pipelines ("Use for
/// Carbon pipelines", ITEM-1268): it admits exactly
/// [`CARBON_PIPELINE_TOOLS`](crate::domain::aegis_presets::CARBON_PIPELINE_TOOLS),
/// read at each call.
pub const CARBON_PIPELINES: &str = "@aegis:carbon-pipelines";

/// The refusal of an `@` entry other than [`LIVE_PLUMBING`] and
/// [`CARBON_PIPELINES`].
pub fn live_preset_refusal(raw: &str) -> String {
    let shown: String = raw.chars().filter(|c| !c.is_control()).take(64).collect();
    format!(
        "'{shown}' is not something a profile can hold; the only live entries are \
         @aegis:plumbing and @aegis:carbon-pipelines."
    )
}

/// The refusal of an `aegis` family pattern (`aegis.*`, `aegis.edge.*`):
/// the aegis tools are granted one by one.
pub fn aegis_family_refusal(pattern: &str) -> String {
    format!(
        "The aegis tools are granted one by one; '{pattern}' is not allowed. Name each tool, \
         such as aegis.task.list."
    )
}

/// D2's sentence: a pattern that admits nothing the owner's plan allows for
/// the profile's connections.
pub fn narrow_refusal(pattern: &str) -> String {
    format!("A profile can only narrow the tools your plan allows; {pattern} is not one of them.")
}

/// The refusal of a binding that is not the owner's own active one (D1).
pub fn binding_refusal(binding: &str) -> String {
    let shown: String = binding
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    format!("'{shown}' is not an active connection of yours.")
}

/// The refusal of a tool pattern of the wrong shape.
pub fn pattern_refusal(pattern: &str) -> String {
    let shown: String = pattern
        .chars()
        .filter(|c| !c.is_control())
        .take(128)
        .collect();
    format!("'{shown}' must be a tool name, or a family of tools written as <family>.*")
}

/// A profile's id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProfileId(pub Uuid);

impl ProfileId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    /// The id a route names, or `None` for anything that is not a UUID.
    pub fn parse(raw: &str) -> Option<Self> {
        Uuid::parse_str(raw).ok().map(Self)
    }
}

impl Default for ProfileId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for ProfileId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// One entry of a profile's allow-list (D1): an exact tool name, or every
/// tool of a family written `<family>.*`. The dot is required, so `github.*`
/// admits `github.list_issues` and never `githubx.list`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ToolPattern {
    /// One tool, by its full name (`mail.reply`).
    Exact(String),
    /// Every tool whose name is `<family>.<something>`.
    Family(String),
    /// `@aegis:plumbing`: every member of the `platform` preset, now and
    /// later (P1).
    LivePlumbing,
    /// `@aegis:carbon-pipelines`: exactly the tools Carbon Forge's pipeline
    /// client calls, as the orchestrator lists them now (ITEM-1268).
    CarbonPipelines,
}

impl ToolPattern {
    /// Parse a pattern; `Err` carries the refusal's sentence.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let well_formed = |s: &str| {
            !s.is_empty()
                && s.split('.').all(|part| {
                    !part.is_empty()
                        && part
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                })
        };
        if raw.starts_with('@') {
            return match raw {
                LIVE_PLUMBING => Ok(Self::LivePlumbing),
                CARBON_PIPELINES => Ok(Self::CarbonPipelines),
                _ => Err(live_preset_refusal(raw)),
            };
        }
        match raw.strip_suffix(".*") {
            Some(family) if well_formed(family) => Ok(Self::Family(family.to_string())),
            Some(_) => Err(pattern_refusal(raw)),
            None if raw.contains('.') && well_formed(raw) => Ok(Self::Exact(raw.to_string())),
            None => Err(pattern_refusal(raw)),
        }
    }

    /// The pattern as written.
    pub fn as_string(&self) -> String {
        match self {
            Self::Exact(name) => name.clone(),
            Self::Family(family) => format!("{family}.*"),
            Self::LivePlumbing => LIVE_PLUMBING.to_string(),
            Self::CarbonPipelines => CARBON_PIPELINES.to_string(),
        }
    }

    /// The family the pattern governs: the name before the first dot.
    pub fn family(&self) -> &str {
        match self {
            Self::Exact(name) => name.split('.').next().unwrap_or(name),
            Self::Family(family) => family.split('.').next().unwrap_or(family),
            Self::LivePlumbing | Self::CarbonPipelines => {
                crate::domain::aegis_presets::AEGIS_FAMILY
            }
        }
    }

    /// Whether the pattern admits `tool_name`, `platform` being the
    /// `platform` preset's members.
    pub fn matches_in(&self, tool_name: &str, platform: &[&str]) -> bool {
        match self {
            Self::LivePlumbing => platform.contains(&tool_name),
            _ => self.matches(tool_name),
        }
    }

    /// Whether the pattern admits `tool_name`.
    pub fn matches(&self, tool_name: &str) -> bool {
        match self {
            Self::LivePlumbing => {
                crate::domain::aegis_presets::platform_members().contains(&tool_name)
            }
            Self::CarbonPipelines => {
                crate::domain::aegis_presets::CARBON_PIPELINE_TOOLS.contains(&tool_name)
            }
            Self::Exact(name) => name == tool_name,
            Self::Family(family) => tool_name
                .strip_prefix(family.as_str())
                .and_then(|rest| rest.strip_prefix('.'))
                .is_some_and(|rest| !rest.is_empty()),
        }
    }
}

/// A profile's allow-list (D2, P1): it admits only what one of its
/// patterns matches; the empty list admits nothing. It never admits what the
/// security context does not; that check is the dispatch's.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolAllowList(pub Vec<ToolPattern>);

impl ToolAllowList {
    /// Whether the list lets `tool_name` through to the security context's
    /// own check: a pattern of it matches it. The empty list admits nothing;
    /// an `aegis.` tool is admitted only by its exact name.
    pub fn admits(&self, tool_name: &str) -> bool {
        if crate::domain::aegis_presets::is_aegis_tool(tool_name) {
            return self.0.iter().any(|p| match p {
                ToolPattern::Exact(name) => name == tool_name,
                ToolPattern::LivePlumbing | ToolPattern::CarbonPipelines => p.matches(tool_name),
                ToolPattern::Family(_) => false,
            });
        }
        self.0.iter().any(|p| p.matches(tool_name))
    }

    /// Whether the list holds any `aegis` entry.
    pub fn has_aegis_entry(&self) -> bool {
        self.0
            .iter()
            .any(|p| p.family() == crate::domain::aegis_presets::AEGIS_FAMILY)
    }

    /// The patterns as written, in order.
    pub fn as_strings(&self) -> Vec<String> {
        self.0.iter().map(ToolPattern::as_string).collect()
    }
}

/// A person's profile (D1).
#[derive(Debug, Clone, PartialEq)]
pub struct Profile {
    pub id: ProfileId,
    pub tenant_id: TenantId,
    /// The owner's `sub`.
    pub user_sub: String,
    pub name: String,
    /// The owner's bindings, in order. A binding revoked or deleted since
    /// stays here and is answered removed on read (D4).
    pub bindings: Vec<CredentialBindingId>,
    pub tools: ToolAllowList,
    /// The default repository: one of the owner's git repository bindings.
    pub repository: Option<Uuid>,
    /// The default Carbon Forge workspace, by id or slug.
    pub notes_workspace: Option<String>,
    pub instructions: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub deleted_at: Option<DateTime<Utc>>,
}

/// A profile name as stored: trimmed and within D1's bounds.
pub fn check_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    let chars = name.chars().count();
    if chars == 0 || chars > NAME_MAX_CHARS {
        return Err(NAME_REFUSAL.to_string());
    }
    Ok(name.to_string())
}

/// `instructions` as stored: none when empty after trimming.
pub fn check_instructions(raw: Option<&str>) -> Result<Option<String>, String> {
    match raw.map(str::trim) {
        None | Some("") => Ok(None),
        Some(text) if text.chars().count() > INSTRUCTIONS_MAX_CHARS => {
            Err(INSTRUCTIONS_REFUSAL.to_string())
        }
        Some(text) => Ok(Some(text.to_string())),
    }
}

/// `notes_workspace` as stored: none when absent.
pub fn check_notes_workspace(raw: Option<&str>) -> Result<Option<String>, String> {
    match raw.map(str::trim) {
        None => Ok(None),
        Some(text)
            if text.is_empty()
                || text.chars().count() > NOTES_WORKSPACE_MAX_CHARS
                || text.chars().any(char::is_control) =>
        {
            Err(NOTES_WORKSPACE_REFUSAL.to_string())
        }
        Some(text) => Ok(Some(text.to_string())),
    }
}

/// Whether a save was made, or refused because the owner already has a
/// profile of that name, ignoring case (D1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileSave {
    Saved,
    NameTaken,
}

/// `admin_audit_log.action` of a change of a profile's tools.
pub const TOOLS_CHANGED_ACTION: &str = "profile.tools.changed";

/// Where a change of a profile's tools came from, as its PATCH says: the
/// conversation and the refused tool whose grant card the person answered.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileChangeSource {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_tool: Option<String>,
}

/// One change of a profile's tools, as the audit records it: who, when,
/// the list before and after, and where the change came from.
#[derive(Debug, Clone, PartialEq)]
pub struct ProfileToolsChange {
    pub profile_id: ProfileId,
    pub tenant_id: TenantId,
    /// The person who made the change: the profile's owner.
    pub actor_sub: String,
    pub at: DateTime<Utc>,
    /// The list before; empty for a profile just made.
    pub before: Vec<String>,
    pub after: Vec<String>,
    pub source: Option<ProfileChangeSource>,
}

/// Where profiles are kept.
#[async_trait]
pub trait ProfileRepository: Send + Sync {
    /// Record a change of a profile's tools in the audit.
    async fn record_tools_change(&self, change: &ProfileToolsChange)
        -> Result<(), RepositoryError>;

    /// Store a new profile.
    async fn insert(&self, profile: &Profile) -> Result<ProfileSave, RepositoryError>;

    /// Replace a stored profile's fields and bindings.
    async fn update(&self, profile: &Profile) -> Result<ProfileSave, RepositoryError>;

    /// A profile that is not deleted.
    async fn find(&self, id: &ProfileId) -> Result<Option<Profile>, RepositoryError>;

    /// The owner's profiles that are not deleted, by name ignoring case.
    async fn list_for_owner(
        &self,
        tenant_id: &TenantId,
        user_sub: &str,
    ) -> Result<Vec<Profile>, RepositoryError>;

    /// Mark a profile deleted; `false` when there was none to delete.
    async fn delete(&self, id: &ProfileId, at: DateTime<Utc>) -> Result<bool, RepositoryError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// D1: a family pattern needs its dot, so `github.*` never admits
    /// `githubx.list`; an exact name admits only itself.
    #[test]
    fn a_family_pattern_needs_its_dot() {
        let github = ToolPattern::parse("github.*").expect("github.* parses");
        let wrong = [
            ("github.list_issues", true),
            ("githubx.list", false),
            ("github", false),
            ("github.", false),
        ]
        .into_iter()
        .filter(|(tool, admitted)| github.matches(tool) != *admitted)
        .collect::<Vec<_>>();
        assert!(wrong.is_empty(), "github.* answered wrongly for {wrong:?}");
        let reply = ToolPattern::parse("mail.reply").expect("mail.reply parses");
        assert!(reply.matches("mail.reply") && !reply.matches("mail.reply_all"));
        assert_eq!(github.family(), "github");
        assert_eq!(reply.family(), "mail");
    }

    /// A pattern of the wrong shape is refused with a sentence naming it.
    #[test]
    fn a_malformed_pattern_is_refused() {
        let mut accepted = Vec::new();
        for raw in [
            "*",
            "mail",
            ".*",
            "mail.*.*",
            "mail..reply",
            "mail.re ply",
            "",
        ] {
            if ToolPattern::parse(raw).is_ok() {
                accepted.push(raw);
            }
        }
        assert!(
            accepted.is_empty(),
            "malformed patterns accepted: {accepted:?}"
        );
        assert_eq!(
            ToolPattern::parse("mail").unwrap_err(),
            "'mail' must be a tool name, or a family of tools written as <family>.*"
        );
    }

    /// There is no All: the empty allow-list admits nothing; a list admits
    /// only what it lists, an aegis tool only by its exact name.
    #[test]
    fn the_empty_allow_list_admits_nothing() {
        assert!(!ToolAllowList::default().admits("mail.send"));
        let aegis = ToolAllowList(vec![
            ToolPattern::parse("aegis.*").unwrap(),
            ToolPattern::parse("aegis.task.list").unwrap(),
        ]);
        assert!(aegis.admits("aegis.task.list") && !aegis.admits("aegis.task.execute"));
        let list = ToolAllowList(vec![ToolPattern::parse("mail.reply").unwrap()]);
        assert!(list.admits("mail.reply"));
        assert!(
            !list.admits("mail.send"),
            "a narrowed list admitted mail.send"
        );
    }

    /// `@aegis:plumbing` admits every member of the `platform` preset, a
    /// member added later included, and nothing else.
    #[test]
    fn the_live_plumbing_preset_admits_its_members_now_and_later() {
        let live = ToolPattern::parse(LIVE_PLUMBING).expect("@aegis:plumbing parses");
        assert_eq!(
            (live.as_string(), live.family()),
            (LIVE_PLUMBING.to_string(), "aegis")
        );
        let list = ToolAllowList(vec![live.clone()]);
        assert!(
            list.admits("aegis.task.list"),
            "plumbing refused a platform tool"
        );
        assert!(
            !list.admits("aegis.task.execute"),
            "plumbing admitted a run tool"
        );
        assert!(!list.admits("mail.send"));
        let later = ["aegis.task.list", "aegis.new.read"];
        assert!(
            live.matches_in("aegis.new.read", &later),
            "a member added later was refused"
        );
        assert!(!live.matches("aegis.new.read"));
    }

    /// ITEM-1268 (ADR-140, Update of 2026-12-22): `@aegis:carbon-pipelines`,
    /// a profile's "Use for Carbon pipelines", admits exactly the tools
    /// Carbon Forge's pipeline client calls, `aegis.workflow.run`,
    /// `aegis.workflow.status`, `aegis.workflow.cancel` and
    /// `aegis.workflow.logs` (DEC-140 clause 16), and no other `aegis` tool; a
    /// list without it admits none.
    #[test]
    fn the_carbon_pipelines_entry_admits_exactly_the_pipeline_tools() {
        let entry =
            ToolPattern::parse("@aegis:carbon-pipelines").expect("@aegis:carbon-pipelines parses");
        assert_eq!(
            (entry.as_string(), entry.family()),
            ("@aegis:carbon-pipelines".to_string(), "aegis")
        );
        let builtin: Vec<String> =
            crate::infrastructure::tool_router::ToolRouter::builtin_dispatchers()
                .into_iter()
                .map(|d| d.name)
                .filter(|name| crate::domain::aegis_presets::is_aegis_tool(name))
                .collect();
        let pipeline = [
            "aegis.workflow.cancel",
            "aegis.workflow.logs",
            "aegis.workflow.run",
            "aegis.workflow.status",
        ];
        assert!(
            pipeline
                .iter()
                .all(|tool| builtin.iter().any(|name| name == tool)),
            "a pipeline tool is no built-in tool"
        );
        let admitted_by = |list: &ToolAllowList| {
            let mut admitted: Vec<&str> = builtin
                .iter()
                .map(String::as_str)
                .filter(|tool| list.admits(tool))
                .collect();
            admitted.sort_unstable();
            admitted
        };
        let enabled = ToolAllowList(vec![entry]);
        assert_eq!(admitted_by(&enabled), pipeline.to_vec());
        assert!(!enabled.admits("mail.send"));
        let disabled = ToolAllowList(vec![ToolPattern::parse("mail.*").unwrap()]);
        assert!(admitted_by(&disabled).is_empty());
        assert!(admitted_by(&ToolAllowList::default()).is_empty());
    }

    /// Any `@` entry but the live ones is refused with its sentence.
    #[test]
    fn another_at_entry_is_refused() {
        for raw in ["@aegis:run", "@aegis:all", "@mail:all", "@"] {
            assert_eq!(
                ToolPattern::parse(raw).unwrap_err(),
                live_preset_refusal(raw)
            );
        }
    }

    /// D1's bounds on the name, the instructions and the workspace.
    #[test]
    fn names_and_defaults_are_bounded() {
        assert_eq!(check_name("  Fundraising ").unwrap(), "Fundraising");
        assert_eq!(check_name("   ").unwrap_err(), NAME_REFUSAL);
        assert_eq!(check_name(&"x".repeat(65)).unwrap_err(), NAME_REFUSAL);
        assert!(check_name(&"x".repeat(64)).is_ok());
        assert_eq!(
            check_instructions(Some(&"x".repeat(4_001))).unwrap_err(),
            INSTRUCTIONS_REFUSAL
        );
        assert_eq!(check_instructions(Some("  ")).unwrap(), None);
        assert_eq!(
            check_notes_workspace(Some("")).unwrap_err(),
            NOTES_WORKSPACE_REFUSAL
        );
    }
}
