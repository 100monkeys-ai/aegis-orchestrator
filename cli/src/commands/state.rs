// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `aegis host-state list|get|versions|plan|apply|archive` and `aegis
//! provider-state list|get|versions|plan|apply|archive`: each runs its
//! `aegis.host_state.*` or `aegis.provider_state.*` tool over a SEAL session
//! in the workspace, never a REST action route (ADR-157: every action runs
//! through SEAL). `get` reads any stored version and what changed between
//! two, and `versions` lists them, both through the `get` tool. A plan or
//! apply the orchestrator gates waits for the person's answer in Zaru, under
//! Approvals, then prints what it came to. `aegis provider-state provider
//! list|get|put|delete` runs the `aegis.provider_state.provider.*` tools the
//! same way: a provider's registration says which tools read and write its
//! objects.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Result};
use clap::Subcommand;
use serde_json::{json, Value};

use crate::commands::edge::spoke::{refused, session};
use crate::commands::secret::{call_and_wait, Outcome};
use crate::daemon::seal_client::SealSession;
use crate::output::{render_serialized, OutputFormat};

/// Which declared state a command acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    /// A HostState: the declared state of a set of edge hosts.
    Host,
    /// A ProviderState: declared objects at a provider.
    Provider,
}

#[derive(Debug, Subcommand)]
pub enum StateCommand {
    /// List the workspace's active states.
    List,
    /// Show one state by name: its active version and manifest, or the
    /// stored version `--version` names. With `--against`, print what
    /// changed from that version to the one shown instead.
    Get {
        name: String,
        /// The number of the stored version to show; the active one if left
        /// out. An archived state is read only this way.
        #[arg(long, value_parser = clap::value_parser!(i32).range(1..))]
        version: Option<i32>,
        /// The number of a stored version to compare with.
        #[arg(long, value_parser = clap::value_parser!(i32).range(1..))]
        against: Option<i32>,
    },
    /// List every stored version of a state by name, the newest first:
    /// its number, whether it is the active one, when it was stored and by
    /// whom.
    Versions { name: String },
    /// Report what applying the state would change; changes nothing.
    Plan {
        name: String,
        /// The id of your App connection, for a provider that takes one.
        #[arg(long)]
        connection: Option<String>,
        /// How long to wait for your answer and the run, in seconds.
        #[arg(long, default_value_t = 3600)]
        wait_seconds: u64,
        /// Ask for the detailed report. A server that cannot give one yet is
        /// sent nothing, and the command says so.
        #[arg(long)]
        verbose: bool,
    },
    /// Converge to the state. Exits non-zero if any host or resource failed.
    Apply {
        name: String,
        /// The id of your App connection, for a provider that takes one.
        #[arg(long)]
        connection: Option<String>,
        /// How long to wait for your answer and the run, in seconds.
        #[arg(long, default_value_t = 3600)]
        wait_seconds: u64,
        /// Ask for the detailed report. A server that cannot give one yet is
        /// sent nothing, and the command says so.
        #[arg(long)]
        verbose: bool,
    },
    /// Archive the state: it leaves the workspace's active states. Nothing
    /// on a host or at a provider is changed, and its versions are kept.
    Archive {
        name: String,
        /// How long to wait for your answer, in seconds, if one is asked.
        #[arg(long, default_value_t = 3600)]
        wait_seconds: u64,
    },
    /// Provider registrations, which provider states are planned and
    /// applied through (`aegis provider-state` only).
    Provider {
        #[command(subcommand)]
        command: ProviderCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum ProviderCommand {
    /// List the provider registrations this workspace can use.
    List,
    /// Show one registration by name, as a file `put` takes.
    Get { name: String },
    /// Register a provider from a YAML or JSON file, or replace the
    /// workspace's registration of that name.
    Put {
        /// The file that holds the registration: one mapping.
        #[arg(long)]
        file: PathBuf,
    },
    /// Delete one of the workspace's registrations by name.
    Delete { name: String },
}

impl Family {
    /// The tool `verb` names in this family.
    fn tool(self, verb: &str) -> String {
        match self {
            Family::Host => format!("aegis.host_state.{verb}"),
            Family::Provider => format!("aegis.provider_state.{verb}"),
        }
    }

    /// The command, as the person types it.
    fn command(self) -> &'static str {
        match self {
            Family::Host => "aegis host-state",
            Family::Provider => "aegis provider-state",
        }
    }
}

/// The tool and arguments of a provider registration command. A `put` reads
/// its file here, so a file that holds no registration sends nothing.
fn registration_call(family: Family, command: ProviderCommand) -> Result<(&'static str, Value)> {
    if family == Family::Host {
        bail!("A host state has no provider registrations: use `aegis provider-state provider`. Nothing was sent.");
    }
    Ok(match command {
        ProviderCommand::List => ("aegis.provider_state.provider.list", json!({})),
        ProviderCommand::Get { name } => {
            ("aegis.provider_state.provider.get", json!({ "name": name }))
        }
        ProviderCommand::Put { file } => {
            let shown = file.display();
            let text = std::fs::read_to_string(&file).map_err(|e| {
                anyhow::anyhow!("{shown} could not be read: {e}. Nothing was sent.")
            })?;
            let registration: Value = serde_yaml::from_str(&text).map_err(|e| {
                anyhow::anyhow!("{shown} is neither YAML nor JSON: {e}. Nothing was sent.")
            })?;
            if !registration.is_object() {
                bail!("{shown} holds no registration: a registration is one mapping, as `aegis provider-state provider get` shows one. Nothing was sent.");
            }
            (
                "aegis.provider_state.provider.put",
                json!({ "registration": registration }),
            )
        }
        ProviderCommand::Delete { name } => (
            "aegis.provider_state.provider.delete",
            json!({ "name": name }),
        ),
    })
}

/// Run `cmd` for `family` on `session`, polling a gated call's card every
/// `every`; the tool's answer, or the run's record once approved.
pub(crate) async fn act(
    session: &SealSession,
    family: Family,
    cmd: StateCommand,
    every: Duration,
) -> Result<Value> {
    let verbose = matches!(
        cmd,
        StateCommand::Plan { verbose: true, .. } | StateCommand::Apply { verbose: true, .. }
    );
    let (verb, name, connection, wait) = match cmd {
        StateCommand::List => ("list", None, None, None),
        StateCommand::Get {
            name,
            version,
            against,
        } => {
            let tool = family.tool("get");
            let mut arguments = json!({ "name": name });
            if let Some(version) = version {
                arguments["version"] = json!(version);
            }
            if let Some(against) = against {
                arguments["against"] = json!(against);
            }
            let answer = session.call_tool(&tool, arguments).await?;
            refused(&tool, &answer)?;
            return Ok(answer);
        }
        StateCommand::Versions { name } => {
            let tool = family.tool("get");
            let answer = session.call_tool(&tool, json!({ "name": name })).await?;
            refused(&tool, &answer)?;
            return Ok(json!({ "name": name, "versions": answer["versions"] }));
        }
        StateCommand::Plan {
            name,
            connection,
            wait_seconds,
            ..
        } => ("plan", Some(name), connection, Some(wait_seconds)),
        StateCommand::Apply {
            name,
            connection,
            wait_seconds,
            ..
        } => ("apply", Some(name), connection, Some(wait_seconds)),
        StateCommand::Archive { name, wait_seconds } => {
            ("archive", Some(name), None, Some(wait_seconds))
        }
        StateCommand::Provider { command } => {
            let (tool, arguments) = registration_call(family, command)?;
            let answer = session.call_tool(tool, arguments).await?;
            refused(tool, &answer)?;
            return Ok(answer);
        }
    };
    let tool = family.tool(verb);
    let mut arguments = match name {
        Some(name) => json!({ "name": name }),
        None => json!({}),
    };
    if let Some(connection) = connection {
        if family == Family::Host {
            bail!("A host state takes no --connection. Nothing was sent.");
        }
        arguments["connection"] = json!(connection);
    }
    let arguments = if verbose {
        detailed(session, &tool, arguments).await?
    } else {
        arguments
    };
    let Some(wait) = wait else {
        let answer = session.call_tool(&tool, arguments).await?;
        refused(&tool, &answer)?;
        return Ok(answer);
    };
    match call_and_wait(session, &tool, arguments, Duration::from_secs(wait), every).await? {
        Outcome::Done(result) => {
            refused(&tool, &result)?;
            Ok(result)
        }
        Outcome::Failed(error) => bail!("Approved, and it failed: {error}"),
        Outcome::Declined => bail!("Declined in Zaru. Nothing was changed."),
        Outcome::Expired => bail!("The request expired unanswered. Nothing was changed."),
    }
}

/// What `answer` shows, one line each: what changed between two versions, a
/// listing's states, a state, a state's stored versions, an archived state's
/// name, or a run's hosts (a host state) or resources (a provider state).
pub(crate) fn lines(family: Family, answer: &Value) -> Vec<String> {
    let (many, one) = match family {
        Family::Host => ("host_states", "host_state"),
        Family::Provider => ("provider_states", "provider_state"),
    };
    // A comparison was asked for: what changed, not the whole state again.
    if let Some(compared) = answer.get("compared").filter(|c| c.is_object()) {
        return compared_lines(compared);
    }
    if let Some(all) = answer.get(many).and_then(Value::as_array) {
        return all.iter().map(|s| state_line(family, s)).collect();
    }
    if let Some(state) = answer.get(one) {
        let mut lines = vec![state_line(family, state)];
        if let Some(yaml) = state.get("manifest_yaml").and_then(Value::as_str) {
            lines.extend(yaml.lines().map(|l| format!("  {l}")));
        }
        return lines;
    }
    if let Some(all) = answer.get("versions").and_then(Value::as_array) {
        return all.iter().map(version_line).collect();
    }
    if let Some(name) = answer.get("archived").and_then(Value::as_str) {
        // Archiving only takes the state out of the active ones: say so,
        // lest it be read as an undo of what was applied.
        let untouched = match family {
            Family::Host => "nothing on its hosts was changed",
            Family::Provider => "nothing at the provider was changed",
        };
        return vec![format!("{name}: archived ({untouched})")];
    }
    if let Some(all) = answer.get("providers").and_then(Value::as_array) {
        let mut lines: Vec<String> = all.iter().map(registration_line).collect();
        // Why a team's own registrations are left out, when they are.
        if let Some(note) = answer.get("note").and_then(Value::as_str) {
            lines.push(note.to_string());
        }
        return lines;
    }
    if let Some(registration) = answer.get("provider").filter(|r| r.is_object()) {
        let mut lines = vec![registration_line(registration)];
        if let Ok(yaml) = serde_yaml::to_string(registration) {
            lines.extend(yaml.lines().map(|l| format!("  {l}")));
        }
        return lines;
    }
    if let Some(name) = answer.get("deleted").and_then(Value::as_str) {
        return vec![format!("{name}: registration deleted")];
    }
    match family {
        Family::Host => host_lines(answer),
        Family::Provider => resource_lines(answer),
    }
}

/// `arguments`, asking `tool` for its detailed report. The server's own
/// listing says first whether the tool takes `verbosity`: one that does not
/// would ignore it, and a short report would pass for a full one.
async fn detailed(session: &SealSession, tool: &str, mut arguments: Value) -> Result<Value> {
    const SEARCH: &str = "aegis.tools.search";
    let asked = session
        .call_tool(SEARCH, json!({ "name_pattern": tool }))
        .await
        .and_then(|found| refused(SEARCH, &found).map(|()| found));
    let found = match asked {
        Ok(found) => found,
        Err(error) => bail!(
            "Nothing was sent: --verbose first asks the server whether {tool} can give a detailed report, and that failed: {error:#}"
        ),
    };
    let mut listed = found["tools"].as_array().into_iter().flatten();
    let Some(entry) = listed.find(|t| t["name"] == tool) else {
        bail!(
            "Nothing was sent: the server does not list {tool} for you, so --verbose cannot tell whether it can give a detailed report."
        );
    };
    let fields = &entry["inputSchema"]["properties"];
    if fields.get("verbosity").is_none() {
        bail!(
            "Nothing was sent: this server's {tool} cannot give a detailed report yet. Run it again without --verbose."
        );
    }
    arguments["verbosity"] = json!("detailed");
    Ok(arguments)
}

fn state_line(family: Family, s: &Value) -> String {
    let f = |k: &str| s.get(k).and_then(Value::as_str).unwrap_or("-").to_string();
    let version = s.get("version").and_then(Value::as_i64).unwrap_or(0);
    let resources = s.get("resources").and_then(Value::as_u64).unwrap_or(0);
    match family {
        Family::Host => format!(
            "{}  v{version}  {}  {resources} resources",
            f("name"),
            f("status")
        ),
        Family::Provider => format!(
            "{}  v{version}  {}  {}  {resources} resources",
            f("name"),
            f("status"),
            f("provider")
        ),
    }
}

/// A stored version: its number, whether it is the active one, when it was
/// stored and by whom.
fn version_line(v: &Value) -> String {
    let f = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("-").to_string();
    let version = v.get("version").and_then(Value::as_i64).unwrap_or(0);
    format!(
        "v{version}  {}  {}  {}",
        f("status"),
        f("created_at"),
        f("created_by")
    )
}

/// What changed from one stored version to another: the two numbers and
/// whether anything changed, then each line as the orchestrator marked it,
/// kept, removed (`- `) or added (`+ `).
fn compared_lines(compared: &Value) -> Vec<String> {
    let number = |k: &str| compared[k].as_i64().unwrap_or(0);
    let verdict = if compared["changed"].as_bool() == Some(false) {
        "no change"
    } else {
        "changed"
    };
    let mut lines = vec![format!(
        "v{} -> v{}: {verdict}",
        number("from"),
        number("to")
    )];
    let diff = compared["diff"].as_str().unwrap_or_default();
    lines.extend(diff.lines().map(str::to_string));
    lines
}

/// A provider registration: its name, whose it is, and how many kinds of
/// object it maps.
fn registration_line(r: &Value) -> String {
    let f = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or("-").to_string();
    let kinds = match r.get("kinds") {
        Some(Value::Array(kinds)) => kinds.len(),
        Some(Value::Object(kinds)) => kinds.len(),
        _ => 0,
    };
    format!("{}  {}  {kinds} kinds", f("name"), f("scope"))
}

/// Each host's outcome, then each host skipped.
fn host_lines(run: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    for host in run["hosts"].as_array().into_iter().flatten() {
        let node = host["node_id"].as_str().unwrap_or("?");
        if host["ok"].as_bool() == Some(true) {
            let changed = host["report"]["changed"].as_u64().unwrap_or(0);
            lines.push(format!("{node}: ok ({changed} changed)"));
        } else {
            let error = host["error"].as_str().unwrap_or("failed");
            lines.push(format!("{node}: failed: {error}"));
        }
    }
    for skipped in run["skipped"].as_array().into_iter().flatten() {
        // `(node_id, reason)`, as the run serialises it.
        lines.push(format!(
            "{}: skipped: {}",
            skipped[0].as_str().unwrap_or("?"),
            skipped[1].as_str().unwrap_or("")
        ));
    }
    lines
}

/// The App's connection of the run, if it used one; each resource's status,
/// then its difference indented.
fn resource_lines(run: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(connection) = run.get("connection") {
        lines.push(format!(
            "connection: {} ({})",
            connection["label"].as_str().unwrap_or("?"),
            connection["id"].as_str().unwrap_or("?")
        ));
    }
    for resource in run["resources"].as_array().into_iter().flatten() {
        lines.push(format!(
            "{}: {}",
            resource["id"].as_str().unwrap_or("?"),
            resource["status"].as_str().unwrap_or("?")
        ));
        for line in resource["diff"].as_str().unwrap_or_default().lines() {
            lines.push(format!("  {line}"));
        }
    }
    lines
}

/// A finished plan or apply: an error when a host or resource failed.
pub(crate) fn outcome(family: Family, answer: &Value) -> Result<()> {
    match family {
        Family::Host => {
            let hosts = answer["hosts"].as_array().map_or(0, Vec::len);
            let failed = answer["failed_hosts"].as_u64().unwrap_or(0);
            if failed > 0 {
                bail!("{failed} of {hosts} hosts failed");
            }
        }
        Family::Provider => {
            let resources = answer["resources"].as_array().map_or(0, Vec::len);
            let failed = answer["failed"].as_u64().unwrap_or(0);
            if failed > 0 {
                bail!("{failed} of {resources} resources failed");
            }
        }
    }
    Ok(())
}

/// The workspace an apply in `family` acts in: the one `named` by
/// `--workspace` or `AEGIS_WORKSPACE`, never the stored choice; refused,
/// saying what the apply changes, when none is named.
fn apply_workspace(family: Family, named: Option<&str>) -> Result<Option<String>> {
    let what = format!("{} apply", family.command());
    match family {
        Family::Host => crate::auth::explicit_workspace_from(named, &what),
        Family::Provider => crate::auth::named_or_refused(named, || {
            format!(
                "{what} changes a workspace's provider resources: name the workspace with --workspace or AEGIS_WORKSPACE (`personal`, or a team's tenant id t-...)."
            )
        }),
    }
}

pub async fn run(
    family: Family,
    cmd: StateCommand,
    host: &str,
    port: u16,
    output: OutputFormat,
) -> Result<()> {
    let ran = matches!(cmd, StateCommand::Plan { .. } | StateCommand::Apply { .. });
    // An apply changes the workspace's hosts or provider objects: it acts
    // only where the person named, never on the stored choice.
    let workspace = if matches!(cmd, StateCommand::Apply { .. }) {
        apply_workspace(family, crate::auth::named_workspace().as_deref())?
    } else {
        crate::auth::selected_workspace()?
    };
    let session = session(host, port, workspace).await?;
    let answer = act(&session, family, cmd, Duration::from_secs(5)).await?;
    if output.is_structured() {
        render_serialized(output, &answer)?;
    } else {
        let lines = lines(family, &answer);
        if lines.is_empty() && !ran {
            println!("None in this workspace.");
        }
        for line in lines {
            println!("{line}");
        }
    }
    if ran {
        outcome(family, &answer)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::handlers::tool_approvals::as_listed;
    use aegis_orchestrator_core::domain::seal_session::EnvelopeVerifier;
    use aegis_orchestrator_core::infrastructure::seal::envelope::SealEnvelope;
    use base64::Engine;
    use clap::Parser;
    use std::sync::{Arc, Mutex};

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        command: StateCommand,
    }

    /// zaru ITEM-2333: the subcommands of `aegis host-state` and `aegis
    /// provider-state` are held to the one list of abilities
    /// (`domain/state_abilities.json` in core). A subcommand the list does
    /// not name fails here, and so does one the list names that does not
    /// exist.
    #[test]
    fn every_state_command_is_on_the_list_of_abilities_and_the_list_names_no_other() {
        use aegis_orchestrator_core::domain::state_abilities::abilities;
        use clap::CommandFactory;
        use std::collections::BTreeSet;

        let cli = Cli::command();
        let mut typed = BTreeSet::new();
        for family in [Family::Host, Family::Provider] {
            let words = family.command().trim_start_matches("aegis ");
            for sub in cli.get_subcommands() {
                let name = sub.get_name();
                let nested: Vec<&str> = sub
                    .get_subcommands()
                    .map(|inner| inner.get_name())
                    .filter(|inner| *inner != "help")
                    .collect();
                if name == "help" {
                    continue;
                }
                if nested.is_empty() {
                    typed.insert(format!("{words} {name}"));
                } else if family == Family::Provider {
                    // `provider` is `aegis provider-state`'s alone: under
                    // `aegis host-state` it refuses and sends nothing.
                    for inner in nested {
                        typed.insert(format!("{words} {name} {inner}"));
                    }
                }
            }
        }
        let listed: BTreeSet<String> = abilities()
            .expect("state_abilities.json is read as the list")
            .iter()
            .filter_map(|a| a.command.at.clone())
            .collect();
        assert_eq!(
            listed, typed,
            "the list's commands (left) are not the commands that exist (right): name the new \
             command in orchestrator/core/src/domain/state_abilities.json with its tool and its \
             request in Zaru, or the reason it has none"
        );
    }

    /// How the fake answers a plan or apply.
    #[derive(Clone, Copy, Default, PartialEq)]
    enum Gate {
        /// Answered at once.
        #[default]
        Open,
        /// `approval_pending`, then approved with the run's record.
        Approved,
        /// `approval_pending`, then denied.
        Denied,
    }

    /// The fake orchestrator: SEAL attest and invoke, the person's
    /// approvals, and every other route recorded as `UNSEALED`.
    #[derive(Default)]
    struct Fake {
        gate: Gate,
        public_key: Vec<u8>,
        /// Each tool call's `params`, and whether its envelope verified.
        calls: Vec<(Value, bool)>,
        paths: Vec<String>,
        /// What `aegis.tools.search` answers.
        tools: Value,
    }
    type Shared = Arc<Mutex<Fake>>;

    fn host_run(check: bool, failed: bool) -> Value {
        json!({
            "name": "web", "version": 3, "check": check, "fleet_command_id": "f-1",
            "hosts": [
                {"node_id": "n-1", "ok": true, "report": {"changed": 2, "failed": 0}},
                if failed {
                    json!({"node_id": "n-2", "ok": false, "error": "package nginx: exit 100"})
                } else {
                    json!({"node_id": "n-2", "ok": true, "report": {"changed": 0, "failed": 0}})
                },
            ],
            "skipped": [["n-3", "Disconnected"]],
            "changed_hosts": 1, "failed_hosts": if failed { 1 } else { 0 },
        })
    }

    fn provider_run(check: bool) -> Value {
        json!({
            "name": "dns", "version": 2, "check": check, "changed": 1, "failed": 0,
            "resources": [
                {"id": "apex", "status": "ok", "diff": ""},
                {"id": "www", "status": "changed", "diff": "content: 1.2.3.4 -> 5.6.7.8"},
            ],
        })
    }

    /// The list, as the orchestrator answers it: through `as_listed`.
    async fn listed(axum::extract::State(f): axum::extract::State<Shared>) -> axum::Json<Value> {
        axum::Json(json!({"requests": [as_listed(card(&f))]}))
    }

    /// The request by its id, whole, as the orchestrator answers it.
    async fn by_id(axum::extract::State(f): axum::extract::State<Shared>) -> axum::Json<Value> {
        axum::Json(json!({"request": card(&f)}))
    }

    /// The gated call's request, whole, as the person's card holds it.
    fn card(f: &Shared) -> Value {
        let mut f = f.lock().unwrap();
        f.paths.push("approvals".into());
        let (params, _) = f.calls.last().cloned().unwrap_or_default();
        match f.gate {
            Gate::Denied => json!({"id": "ap-7", "status": "denied"}),
            _ => json!({"id": "ap-7", "status": "approved_once",
            "result": answer(
                params["name"].as_str().unwrap_or_default(),
                &params["arguments"],
            )}),
        }
    }

    /// A `get`, as the orchestrator answers it: the state under `one`, each
    /// stored version without its text, and what changed when the call
    /// names a version to compare `against`.
    fn got(one: &str, state: Value, arguments: &Value) -> Value {
        let mut answer = json!({"versions": [
            {"version": 3, "status": "active", "created_by": "alice",
             "created_at": "2026-12-31T10:00:00+00:00"},
            {"version": 2, "status": "archived", "created_by": "bob",
             "created_at": "2026-12-30T10:00:00+00:00"}]});
        answer[one] = state;
        if !arguments["against"].is_null() {
            answer["compared"] = json!({"from": arguments["against"], "to": 3, "changed": true,
                "diff": "  a: 1\n- b: 2\n+ b: 3"});
        }
        answer
    }

    fn answer(name: &str, arguments: &Value) -> Value {
        let named = arguments["name"].as_str().unwrap_or_default();
        match name {
            "aegis.host_state.list" => json!({"host_states": [
                {"name": "web", "version": 3, "status": "active", "resources": 4}]}),
            "aegis.host_state.get" => got(
                "host_state",
                json!({"name": named, "version": 3, "status": "active", "resources": 4}),
                arguments,
            ),
            "aegis.provider_state.list" => json!({"provider_states": [
                {"name": "dns", "version": 2, "status": "active", "provider": "cloudflare", "resources": 2}]}),
            "aegis.provider_state.get" => got(
                "provider_state",
                json!({"name": named, "version": 2, "status": "active", "provider": "cloudflare", "resources": 2}),
                arguments,
            ),
            "aegis.host_state.plan" => host_run(true, false),
            "aegis.host_state.apply" => host_run(false, false),
            "aegis.provider_state.plan" => provider_run(true),
            "aegis.provider_state.apply" => provider_run(false),
            "aegis.host_state.archive" | "aegis.provider_state.archive" if named == "gone" => {
                json!({"error": "no state named gone"})
            }
            "aegis.host_state.archive" | "aegis.provider_state.archive" => {
                json!({"archived": named})
            }
            "aegis.provider_state.provider.list" => json!({"providers": [
                {"name": "cloudflare", "scope": "platform", "kinds": [{}, {}]}]}),
            "aegis.provider_state.provider.get" => json!({"provider":
                {"name": named, "scope": "workspace", "kinds": []}}),
            "aegis.provider_state.provider.put" => {
                json!({"provider": arguments["registration"]})
            }
            "aegis.provider_state.provider.delete" => json!({"deleted": named}),
            other => json!({"error": format!("unknown tool {other}")}),
        }
    }

    async fn serve(gate: Gate) -> (Shared, SealSession) {
        use axum::extract::{Request, State};
        use axum::routing::{get, post};
        let fake: Shared = Default::default();
        fake.lock().unwrap().gate = gate;
        let app = axum::Router::new()
            .route(
                "/v1/seal/attest",
                post(
                    |State(f): State<Shared>, axum::Json(b): axum::Json<Value>| async move {
                        let mut f = f.lock().unwrap();
                        f.paths.push("attest".into());
                        f.public_key = base64::engine::general_purpose::STANDARD
                            .decode(b["public_key"].as_str().unwrap_or_default())
                            .unwrap_or_default();
                        axum::Json(json!({"status": "ok", "security_token": "t"}))
                    },
                ),
            )
            .route(
                "/v1/seal/invoke",
                post(
                    |State(f): State<Shared>, axum::Json(e): axum::Json<Value>| async move {
                        let mut f = f.lock().unwrap();
                        f.paths.push("invoke".into());
                        let envelope = SealEnvelope {
                            protocol: e["protocol"].as_str().unwrap_or_default().to_string(),
                            security_token: e["security_token"]
                                .as_str()
                                .unwrap_or_default()
                                .to_string()
                                .into(),
                            signature: e["signature"].as_str().unwrap_or_default().to_string(),
                            payload: e["payload"].clone(),
                            timestamp: e["timestamp"].as_str().unwrap_or_default().to_string(),
                        };
                        let signed = envelope.verify_signature(&f.public_key).is_ok();
                        let params = e["payload"]["params"].clone();
                        f.calls.push((params.clone(), signed));
                        let name = params["name"].as_str().unwrap_or_default();
                        let gated = name.ends_with(".plan")
                            || name.ends_with(".apply")
                            || name.ends_with(".archive");
                        if gated && f.gate != Gate::Open {
                            return axum::Json(
                                json!({"status": "approval_pending", "approval_id": "ap-7"}),
                            );
                        }
                        if name == "aegis.tools.search" {
                            return axum::Json(f.tools.clone());
                        }
                        axum::Json(answer(name, &params["arguments"]))
                    },
                ),
            )
            .route("/v1/tool-approvals", get(listed))
            .route("/v1/tool-approvals/{id}", get(by_id))
            .fallback(|State(f): State<Shared>, request: Request| async move {
                f.lock().unwrap().paths.push(format!(
                    "UNSEALED {} {}",
                    request.method(),
                    request.uri().path()
                ));
                (axum::http::StatusCode::UNAUTHORIZED, "REST action route")
            })
            .with_state(fake.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = crate::daemon::DaemonClient::new("127.0.0.1", port)
            .unwrap()
            .with_auth("person-access-token".to_string())
            .with_tenant(Some("t-465fa94f-36a6-464b-b82d-88f2bc07b03e".to_string()));
        let session = SealSession::attest(client, "zaru-pro")
            .await
            .expect("attested");
        (fake, session)
    }

    /// The command the person types.
    fn typed(args: &[&str]) -> StateCommand {
        Cli::try_parse_from(std::iter::once("state").chain(args.iter().copied()))
            .unwrap_or_else(|e| panic!("{e}"))
            .command
    }

    fn plan(name: &str) -> StateCommand {
        typed(&["plan", name, "--wait-seconds", "5"])
    }

    fn apply(name: &str) -> StateCommand {
        typed(&["apply", name, "--wait-seconds", "5"])
    }

    fn archive(name: &str) -> StateCommand {
        StateCommand::Archive {
            name: name.into(),
            wait_seconds: 5,
        }
    }

    fn registration(command: ProviderCommand) -> StateCommand {
        StateCommand::Provider { command }
    }

    fn get(name: &str) -> StateCommand {
        StateCommand::Get {
            name: name.into(),
            version: None,
            against: None,
        }
    }

    /// A registration file in the temp folder, removed when dropped.
    struct RegistrationFile(std::path::PathBuf);

    impl RegistrationFile {
        fn holding(tag: &str, text: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "aegis-state-registration-{}-{tag}.yaml",
                std::process::id()
            ));
            std::fs::write(&path, text).unwrap();
            Self(path)
        }
    }

    impl Drop for RegistrationFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    const EVERY: Duration = Duration::from_millis(10);

    /// No call reached a route outside SEAL; every tool call was signed.
    fn sealed_only(fake: &Fake) {
        let unsealed: Vec<_> = fake
            .paths
            .iter()
            .filter(|p| p.starts_with("UNSEALED"))
            .collect();
        assert!(unsealed.is_empty(), "a REST route was called: {unsealed:?}");
        assert!(
            fake.calls.iter().all(|(_, signed)| *signed),
            "an envelope did not verify under the attested key"
        );
    }

    fn names(fake: &Fake) -> Vec<Value> {
        fake.calls.iter().map(|(p, _)| p["name"].clone()).collect()
    }

    #[tokio::test]
    async fn state_host_plan_and_apply_call_the_host_state_tools_over_seal() {
        let (fake, session) = serve(Gate::Open).await;
        let planned = act(&session, Family::Host, plan("web"), EVERY)
            .await
            .unwrap();
        assert_eq!(planned["check"], true);
        let applied = act(&session, Family::Host, apply("web"), EVERY)
            .await
            .unwrap();
        assert_eq!(applied["check"], false);
        let f = fake.lock().unwrap();
        sealed_only(&f);
        assert_eq!(
            names(&f),
            vec!["aegis.host_state.plan", "aegis.host_state.apply"]
        );
        assert_eq!(f.calls[0].0["arguments"], json!({"name": "web"}));
        assert_eq!(f.calls[1].0["arguments"], json!({"name": "web"}));
    }

    #[tokio::test]
    async fn state_provider_plan_and_apply_call_the_provider_state_tools_over_seal() {
        let (fake, session) = serve(Gate::Open).await;
        act(&session, Family::Provider, plan("dns"), EVERY)
            .await
            .unwrap();
        let applied = act(&session, Family::Provider, apply("dns"), EVERY)
            .await
            .unwrap();
        assert_eq!(applied["changed"], 1);
        let f = fake.lock().unwrap();
        sealed_only(&f);
        assert_eq!(
            names(&f),
            vec!["aegis.provider_state.plan", "aegis.provider_state.apply"]
        );
        assert_eq!(f.calls[0].0["arguments"], json!({"name": "dns"}));
        assert_eq!(f.calls[1].0["arguments"], json!({"name": "dns"}));
    }

    /// An App's connection is named in the call; a host state takes none.
    #[tokio::test]
    async fn state_a_provider_plan_and_apply_name_an_apps_connection() {
        let id = "5b0f7a52-3c1d-4e6f-8a9b-0c1d2e3f4a5b";
        let (fake, session) = serve(Gate::Open).await;
        for act_word in ["plan", "apply"] {
            let parsed =
                Cli::try_parse_from(["provider-state", act_word, "dns", "--connection", id])
                    .unwrap();
            act(&session, Family::Provider, parsed.command, EVERY)
                .await
                .unwrap();
            let parsed =
                Cli::try_parse_from(["host-state", act_word, "web", "--connection", id]).unwrap();
            assert!(act(&session, Family::Host, parsed.command, EVERY)
                .await
                .is_err());
        }
        let f = fake.lock().unwrap();
        assert_eq!(f.calls.len(), 2);
        for (params, _) in &f.calls {
            assert_eq!(
                params["arguments"],
                json!({"name": "dns", "connection": id})
            );
        }
        let mut run = provider_run(true);
        run["connection"] = json!({"id": id, "label": "The App"});
        assert_eq!(
            lines(Family::Provider, &run)[0],
            format!("connection: The App ({id})")
        );
    }

    #[tokio::test]
    async fn state_list_and_get_call_their_tools_over_seal() {
        let (fake, session) = serve(Gate::Open).await;
        for family in [Family::Host, Family::Provider] {
            act(&session, family, StateCommand::List, EVERY)
                .await
                .unwrap();
            let shown = act(&session, family, get("web"), EVERY).await.unwrap();
            // The state and its manifest, as before: its versions are told
            // by `versions`.
            assert_eq!(lines(family, &shown).len(), 1, "{shown}");
        }
        let f = fake.lock().unwrap();
        sealed_only(&f);
        assert_eq!(
            names(&f),
            vec![
                "aegis.host_state.list",
                "aegis.host_state.get",
                "aegis.provider_state.list",
                "aegis.provider_state.get"
            ]
        );
        assert_eq!(f.calls[0].0["arguments"], json!({}));
        assert_eq!(f.calls[1].0["arguments"], json!({"name": "web"}));
    }

    /// An older version is read, and two are compared, by the same `get`
    /// tool: `--version` and `--against` go into its call, and a comparison
    /// prints what changed, not the whole state again (zaru ITEM-2333).
    #[tokio::test]
    async fn state_get_names_an_older_version_and_the_one_to_compare_against() {
        let (fake, session) = serve(Gate::Open).await;
        let parsed = Cli::try_parse_from(&["host-state", "get", "web", "--version", "2"]).unwrap();
        let older = act(&session, Family::Host, parsed.command, EVERY)
            .await
            .unwrap();
        assert_eq!(
            lines(Family::Host, &older),
            vec!["web  v3  active  4 resources"]
        );
        let parsed = Cli::try_parse_from(&[
            "provider-state",
            "get",
            "dns",
            "--version",
            "3",
            "--against",
            "2",
        ])
        .unwrap();
        let compared = act(&session, Family::Provider, parsed.command, EVERY)
            .await
            .unwrap();
        assert_eq!(
            lines(Family::Provider, &compared),
            vec!["v2 -> v3: changed", "  a: 1", "- b: 2", "+ b: 3"]
        );
        let f = fake.lock().unwrap();
        sealed_only(&f);
        assert_eq!(
            names(&f),
            vec!["aegis.host_state.get", "aegis.provider_state.get"]
        );
        assert_eq!(
            f.calls[0].0["arguments"],
            json!({"name": "web", "version": 2})
        );
        assert_eq!(
            f.calls[1].0["arguments"],
            json!({"name": "dns", "version": 3, "against": 2})
        );
    }

    /// `versions` lists every stored version through the same `get` tool,
    /// the newest first, and answers nothing else of the state.
    #[tokio::test]
    async fn state_versions_lists_every_stored_version_through_get() {
        for (family, tool) in [
            (Family::Host, "aegis.host_state.get"),
            (Family::Provider, "aegis.provider_state.get"),
        ] {
            let (fake, session) = serve(Gate::Open).await;
            let parsed = Cli::try_parse_from(&["state", "versions", "web"]).unwrap();
            let listed = act(&session, family, parsed.command, EVERY).await.unwrap();
            assert_eq!(listed["name"], "web", "{listed}");
            assert!(listed.get("host_state").is_none(), "{listed}");
            assert!(listed.get("provider_state").is_none(), "{listed}");
            assert_eq!(
                lines(family, &listed),
                vec![
                    "v3  active  2026-12-31T10:00:00+00:00  alice",
                    "v2  archived  2026-12-30T10:00:00+00:00  bob",
                ]
            );
            let f = fake.lock().unwrap();
            sealed_only(&f);
            assert_eq!(names(&f), vec![tool]);
            assert_eq!(f.calls[0].0["arguments"], json!({"name": "web"}));
        }
    }

    #[test]
    fn state_a_comparison_that_found_no_change_says_so() {
        let same = json!({"compared": {"from": 2, "to": 2, "changed": false, "diff": "  a: 1"}});
        assert_eq!(
            lines(Family::Host, &same),
            vec!["v2 -> v2: no change", "  a: 1"]
        );
    }

    #[tokio::test]
    async fn state_an_approved_apply_waits_for_the_card_and_answers_the_run() {
        for family in [Family::Host, Family::Provider] {
            let (fake, session) = serve(Gate::Approved).await;
            let record = act(&session, family, apply("web"), EVERY).await.unwrap();
            assert_eq!(record["check"], false, "{record}");
            let f = fake.lock().unwrap();
            sealed_only(&f);
            assert_eq!(f.calls.len(), 1, "the tool was called more than once");
            assert!(
                f.paths.iter().any(|p| p == "approvals"),
                "the card was not waited for"
            );
        }
    }

    #[tokio::test]
    async fn state_a_denied_plan_or_apply_is_an_error_and_changes_nothing() {
        for (family, cmd) in [
            (Family::Host, apply("web")),
            (Family::Provider, plan("dns")),
        ] {
            let (fake, session) = serve(Gate::Denied).await;
            let refused = act(&session, family, cmd, EVERY).await.unwrap_err();
            assert!(refused.to_string().contains("Declined"), "{refused}");
            let f = fake.lock().unwrap();
            sealed_only(&f);
            assert_eq!(f.calls.len(), 1);
            assert!(f.paths.iter().any(|p| p == "approvals"));
        }
    }

    #[tokio::test]
    async fn state_archive_calls_its_tool_over_seal_and_says_what_it_left_alone() {
        let (fake, session) = serve(Gate::Open).await;
        let host = act(&session, Family::Host, archive("web"), EVERY)
            .await
            .unwrap();
        let provider = act(&session, Family::Provider, archive("dns"), EVERY)
            .await
            .unwrap();
        assert_eq!(host, json!({"archived": "web"}));
        assert_eq!(
            lines(Family::Host, &host),
            vec!["web: archived (nothing on its hosts was changed)"]
        );
        assert_eq!(
            lines(Family::Provider, &provider),
            vec!["dns: archived (nothing at the provider was changed)"]
        );
        let f = fake.lock().unwrap();
        sealed_only(&f);
        assert_eq!(
            names(&f),
            vec!["aegis.host_state.archive", "aegis.provider_state.archive"]
        );
        assert_eq!(f.calls[0].0["arguments"], json!({"name": "web"}));
        assert_eq!(f.calls[1].0["arguments"], json!({"name": "dns"}));
    }

    #[tokio::test]
    async fn state_an_archive_of_a_state_that_is_not_there_is_an_error() {
        let (fake, session) = serve(Gate::Open).await;
        let refused = act(&session, Family::Host, archive("gone"), EVERY)
            .await
            .unwrap_err();
        assert!(
            refused
                .to_string()
                .contains("aegis.host_state.archive was refused: no state named gone"),
            "{refused}"
        );
        let f = fake.lock().unwrap();
        sealed_only(&f);
        assert_eq!(f.calls.len(), 1);
    }

    #[tokio::test]
    async fn state_a_gated_archive_waits_for_the_card_and_a_denied_one_is_an_error() {
        {
            let (fake, session) = serve(Gate::Approved).await;
            let record = act(&session, Family::Host, archive("web"), EVERY)
                .await
                .unwrap();
            assert_eq!(record, json!({"archived": "web"}));
            let f = fake.lock().unwrap();
            sealed_only(&f);
            assert_eq!(f.calls.len(), 1, "the tool was called more than once");
            assert!(
                f.paths.iter().any(|p| p == "approvals"),
                "the card was not waited for"
            );
        }
        let (fake, session) = serve(Gate::Denied).await;
        let refused = act(&session, Family::Provider, archive("dns"), EVERY)
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("Declined"), "{refused}");
        let f = fake.lock().unwrap();
        sealed_only(&f);
        assert_eq!(f.calls.len(), 1);
    }

    #[tokio::test]
    async fn state_provider_registrations_are_listed_shown_put_and_deleted_over_seal() {
        let file = RegistrationFile::holding("put", "name: gh-labels\nserver: github\nkinds: []\n");
        let (fake, session) = serve(Gate::Open).await;
        let run = |command| act(&session, Family::Provider, registration(command), EVERY);
        let listed = run(ProviderCommand::List).await.unwrap();
        assert_eq!(
            lines(Family::Provider, &listed),
            vec!["cloudflare  platform  2 kinds"]
        );
        let shown = run(ProviderCommand::Get {
            name: "cloudflare".into(),
        })
        .await
        .unwrap();
        let shown = lines(Family::Provider, &shown);
        assert_eq!(shown[0], "cloudflare  workspace  0 kinds");
        assert!(
            shown.contains(&"  name: cloudflare".to_string()),
            "the registration is not shown as it would be put: {shown:?}"
        );
        let put = run(ProviderCommand::Put {
            file: file.0.clone(),
        })
        .await
        .unwrap();
        assert_eq!(put["provider"]["name"], "gh-labels");
        let deleted = run(ProviderCommand::Delete {
            name: "gh-labels".into(),
        })
        .await
        .unwrap();
        assert_eq!(
            lines(Family::Provider, &deleted),
            vec!["gh-labels: registration deleted"]
        );
        let f = fake.lock().unwrap();
        sealed_only(&f);
        assert_eq!(
            names(&f),
            vec![
                "aegis.provider_state.provider.list",
                "aegis.provider_state.provider.get",
                "aegis.provider_state.provider.put",
                "aegis.provider_state.provider.delete"
            ]
        );
        assert_eq!(f.calls[0].0["arguments"], json!({}));
        assert_eq!(f.calls[1].0["arguments"], json!({"name": "cloudflare"}));
        assert_eq!(
            f.calls[2].0["arguments"],
            json!({"registration": {"name": "gh-labels", "server": "github", "kinds": []}})
        );
        assert_eq!(f.calls[3].0["arguments"], json!({"name": "gh-labels"}));
    }

    #[tokio::test]
    async fn state_a_host_state_has_no_provider_registrations_and_sends_nothing() {
        let (fake, session) = serve(Gate::Open).await;
        let refused = act(
            &session,
            Family::Host,
            registration(ProviderCommand::List),
            EVERY,
        )
        .await
        .unwrap_err();
        assert!(
            refused
                .to_string()
                .contains("aegis provider-state provider"),
            "{refused}"
        );
        assert!(fake.lock().unwrap().calls.is_empty());
    }

    #[tokio::test]
    async fn state_a_file_that_holds_no_registration_is_refused_before_any_call() {
        let file = RegistrationFile::holding("no-mapping", "- name: gh-labels\n");
        let (fake, session) = serve(Gate::Open).await;
        for path in [
            file.0.clone(),
            std::env::temp_dir().join("aegis-state-registration-that-is-not-there.yaml"),
        ] {
            let refused = act(
                &session,
                Family::Provider,
                registration(ProviderCommand::Put { file: path }),
                EVERY,
            )
            .await
            .unwrap_err();
            assert!(
                refused.to_string().contains("Nothing was sent"),
                "{refused}"
            );
        }
        assert!(fake.lock().unwrap().calls.is_empty());
    }

    #[test]
    fn state_an_apply_shows_each_host_and_fails_when_one_failed() {
        let run = host_run(false, true);
        assert_eq!(
            lines(Family::Host, &run),
            vec![
                "n-1: ok (2 changed)",
                "n-2: failed: package nginx: exit 100",
                "n-3: skipped: Disconnected",
            ]
        );
        let failed = outcome(Family::Host, &run).unwrap_err();
        assert!(
            failed.to_string().contains("1 of 2 hosts failed"),
            "{failed}"
        );
        assert!(outcome(Family::Host, &host_run(false, false)).is_ok());
    }

    #[test]
    fn state_a_provider_run_shows_each_resource_and_fails_when_one_failed() {
        let run = provider_run(true);
        assert_eq!(
            lines(Family::Provider, &run),
            vec!["apex: ok", "www: changed", "  content: 1.2.3.4 -> 5.6.7.8"]
        );
        assert!(outcome(Family::Provider, &run).is_ok());
        let failed = json!({"resources": [{"id": "www", "status": "failed", "diff": "403"}],
                            "failed": 1});
        assert!(outcome(Family::Provider, &failed).is_err());
    }

    /// Each family, and the word its tools carry.
    const FAMILIES: [(Family, &str); 2] = [
        (Family::Host, "host_state"),
        (Family::Provider, "provider_state"),
    ];

    /// The listing of `tool` by a server whose tool takes `fields`.
    fn listing(tool: &str, fields: Value) -> Value {
        let schema = json!({"type": "object", "properties": fields});
        json!({"tools": [{"name": tool, "inputSchema": schema}], "totalMatches": 1})
    }

    #[tokio::test]
    async fn state_verbose_asks_for_the_detailed_report() {
        for (family, of) in FAMILIES {
            for verb in ["plan", "apply"] {
                for gate in [Gate::Open, Gate::Approved] {
                    let tool = format!("aegis.{of}.{verb}");
                    let (fake, session) = serve(gate).await;
                    fake.lock().unwrap().tools =
                        listing(&tool, json!({"name": {}, "verbosity": {}}));
                    let cmd = typed(&[verb, "web", "--verbose"]);
                    act(&session, family, cmd, EVERY).await.unwrap();
                    let f = fake.lock().unwrap();
                    sealed_only(&f);
                    assert_eq!(names(&f), vec!["aegis.tools.search", tool.as_str()]);
                    assert_eq!(f.calls[0].0["arguments"], json!({ "name_pattern": tool }));
                    assert_eq!(
                        f.calls[1].0["arguments"],
                        json!({"name": "web", "verbosity": "detailed"})
                    );
                }
            }
        }
    }

    /// A server that does not know the field would ignore it, and one that
    /// does not answer the question leaves it open: either way the plan or
    /// apply is not sent, and no card is raised.
    #[tokio::test]
    async fn state_verbose_sends_nothing_unless_the_server_knows_the_level() {
        for (family, of) in FAMILIES {
            for verb in ["plan", "apply"] {
                let tool = format!("aegis.{of}.{verb}");
                for (tools, why) in [
                    (listing(&tool, json!({"name": {}})), "Run it again without"),
                    (json!({"tools": [], "totalMatches": 0}), "does not list"),
                    (json!({"error": "no such tool"}), "no such tool"),
                ] {
                    let (fake, session) = serve(Gate::Approved).await;
                    fake.lock().unwrap().tools = tools;
                    let cmd = typed(&[verb, "web", "--verbose"]);
                    let said = act(&session, family, cmd, EVERY)
                        .await
                        .unwrap_err()
                        .to_string();
                    assert!(said.starts_with("Nothing was sent: "), "{said}");
                    assert!(said.contains(&tool), "{said}");
                    assert!(said.contains(why), "{said}");
                    let f = fake.lock().unwrap();
                    assert_eq!(names(&f), vec!["aegis.tools.search"]);
                    assert!(!f.paths.iter().any(|p| p == "approvals"));
                }
            }
        }
    }

    #[test]
    fn state_a_listing_shows_one_line_per_state() {
        let hosts = answer("aegis.host_state.list", &json!({}));
        assert_eq!(
            lines(Family::Host, &hosts),
            vec!["web  v3  active  4 resources"]
        );
        let providers = answer("aegis.provider_state.list", &json!({}));
        assert_eq!(
            lines(Family::Provider, &providers),
            vec!["dns  v2  active  cloudflare  2 resources"]
        );
    }

    #[test]
    fn state_an_apply_without_a_named_workspace_says_what_it_changes() {
        let refused = apply_workspace(Family::Provider, None).unwrap_err();
        assert_eq!(
            refused.to_string(),
            "aegis provider-state apply changes a workspace's provider resources: name the workspace with --workspace or AEGIS_WORKSPACE (`personal`, or a team's tenant id t-...)."
        );
        let refused = apply_workspace(Family::Host, None).unwrap_err();
        assert_eq!(
            refused.to_string(),
            "aegis host-state apply changes a workspace's hosts: name the workspace with --workspace (`personal`, or a team's tenant id t-...)."
        );
        assert_eq!(
            apply_workspace(Family::Provider, Some("personal")).unwrap(),
            None
        );
    }

    #[test]
    fn state_the_subcommands_parse() {
        let parsed = Cli::try_parse_from(["host-state", "apply", "web"]).unwrap();
        assert!(matches!(
            parsed.command,
            StateCommand::Apply { ref name, wait_seconds: 3600, .. } if name == "web"
        ));
        let parsed =
            Cli::try_parse_from(["provider-state", "plan", "dns", "--wait-seconds", "9"]).unwrap();
        assert!(matches!(
            parsed.command,
            StateCommand::Plan { ref name, wait_seconds: 9, .. } if name == "dns"
        ));
        assert!(Cli::try_parse_from(["host-state", "apply"]).is_err());
        let parsed = Cli::try_parse_from(["provider-state", "archive", "dns"]).unwrap();
        assert!(matches!(
            parsed.command,
            StateCommand::Archive { ref name, wait_seconds: 3600 } if name == "dns"
        ));
        assert!(Cli::try_parse_from(["host-state", "archive"]).is_err());
        let parsed =
            Cli::try_parse_from(["provider-state", "provider", "put", "--file", "r.yaml"]).unwrap();
        assert!(matches!(
            parsed.command,
            StateCommand::Provider {
                command: ProviderCommand::Put { ref file }
            } if file == std::path::Path::new("r.yaml")
        ));
        assert!(Cli::try_parse_from(["provider-state", "provider", "put"]).is_err());
        assert!(Cli::try_parse_from(["provider-state", "provider", "delete"]).is_err());
        assert!(matches!(
            Cli::try_parse_from(["host-state", "list"]).unwrap().command,
            StateCommand::List
        ));
        let parsed = Cli::try_parse_from(["host-state", "get", "web"]).unwrap();
        assert!(matches!(
            parsed.command,
            StateCommand::Get { ref name, version: None, against: None } if name == "web"
        ));
        let parsed = Cli::try_parse_from(["host-state", "get", "web", "--against", "1"]).unwrap();
        assert!(matches!(
            parsed.command,
            StateCommand::Get {
                version: None,
                against: Some(1),
                ..
            }
        ));
        assert!(Cli::try_parse_from(["host-state", "get", "web", "--version", "first"]).is_err());
        assert!(Cli::try_parse_from(["host-state", "get", "web", "--version", "0"]).is_err());
        assert!(Cli::try_parse_from(["host-state", "versions"]).is_err());
        let parsed = Cli::try_parse_from(["provider-state", "versions", "dns"]).unwrap();
        assert!(matches!(
            parsed.command,
            StateCommand::Versions { ref name } if name == "dns"
        ));
    }
}
