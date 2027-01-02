// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Tool Router
//!
//! Infrastructure layer catalogue of the orchestrator's builtin tools and of
//! what the approval gate and the inner-loop judge know of every tool.
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure Layer
//! - **Purpose:** Lists the builtin tools with their schemas, and answers
//!   whether a tool skips the judge or waits at the approval gate. The
//!   orchestrator runs no MCP server process of its own: a tool it does not
//!   serve comes through the SEAL gateway (AEGIS ADR-132 G1, G4).
//!
//! # Related ADRs
//!
//! - ADR-033: Orchestrator-Mediated MCP Tool Routing
//! - ADR-035: Signed Envelope Attestation Layer (SEAL)
//! - ADR-038: Agent Iteration and Tool Gateway
//!
//! # Tool naming conventions
//!
//! Builtin tool names are defined canonically in `BUILTIN_TOOL_DEFINITIONS`.
//! For filesystem tools, the canonical create-directory name is `fs.create_dir`.

use crate::domain::node_config::{BuiltinDispatcherConfig, ToolCapabilityConfig};
use crate::domain::tool_approval::ApprovalContract;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The SEAL security context of an AEGIS operator: the only context in
/// which an operator-only tool is admitted ([`ToolRouter::operator_gate_admits`]).
pub const OPERATOR_CONTEXT: &str = "aegis-system-operator";

// =============================================================================
// ToolRouter — Routes tool requests to the correct MCP server
// =============================================================================

/// The catalogue of builtin tools, and what the approval gate and the
/// inner-loop judge know of each tool by name.
pub struct ToolRouter {
    builtin_dispatchers: Vec<BuiltinDispatcherConfig>,
    /// `spec.tool_capabilities`: which tools the orchestrator does not serve
    /// itself carry `requires_approval` (AEGIS ADR-126 D1) and what each
    /// declares to the gate (its Update of 2026-10-04, clause 1), by pattern.
    tool_capabilities: Vec<ToolCapabilityConfig>,
}

/// Canonical structured definition of one builtin tool dispatcher.
///
/// Every tool name, description, and per-tool behavior flag (`skip_judge`,
/// `edge_executor`, `fleet_capable`) lives in a single row of
/// `BUILTIN_TOOL_DEFINITIONS`. Consumers derive their behavior from this
/// registry — there is no secondary list to keep in sync.
///
/// `skip_judge`: read-only / low-risk tools (and manifest deployment tools
/// whose YAML payload would be misread by the tool-call-policy-judge) bypass
/// the inner-loop semantic judge. Manifest deployment tools (aegis.agent.*
/// create/update/delete, aegis.workflow.* create/update) are included
/// because they accept a `manifest_yaml` payload that may textually contain
/// tool names such as `cmd.run` or `fs.*` as part of `spec.tools`. The judge
/// would hallucinate violations from that text; skipping it is correct
/// because these are registry-write operations with their own structural
/// validation via aegis.schema.validate before they reach this point.
///
/// `edge_executor`: ADR-117 tools whose canonical execution target is the
/// edge daemon rather than the local builtin / MCP / SEAL chain. `list_tools`
/// advertises `executor = "edge"` for these. No builtin is one today: the
/// fleet tools run on the controller, which fans out (see
/// [`runs_on_the_controller`]).
///
/// `fleet_capable`: ADR-117 tools eligible for fleet (multi-target) fan
/// out via `aegis.edge.fleet.invoke`. Currently only that tool itself; the
/// list / cancel siblings are coordination tools that do not fan out
/// further.
///
/// `requires_approval`: AEGIS ADR-126 D1 outbound tools: an agent's call
/// waits for its user's answer at the approval gate. A node configuration's
/// capability entry may gate further tools; it cannot clear this mark.
/// `mail.send` and `mail.reply` carry it (AEGIS ADR-125's Update of
/// 2026-10-07 (3) clause 12), as do `mail.delete` (its Update of
/// 2026-10-08 (4) clause 20), `mail.archive` (its Update of 2026-10-08
/// (5) clause 29) and `mail.forward` (its clause 35).
pub(crate) struct BuiltinToolDefinition {
    name: &'static str,
    description: &'static str,
    skip_judge: bool,
    edge_executor: bool,
    fleet_capable: bool,
    requires_approval: bool,
    /// The tool only reads: no call of it changes anything (P1: only such
    /// a tool may be in the `platform` preset).
    read_only: bool,
    /// Only an operator may use the tool: refused at dispatch to every other
    /// caller ([`ToolRouter::operator_gate_admits`]), and never granted in
    /// one click.
    operator_only: bool,
}

/// Whether `tool_name` is a fleet tool, which the controller runs: it
/// resolves the targets and fans out, so the edge pre-routing hook leaves it
/// alone (AEGIS ADR-117; DEC-117 clauses 7 and 8).
pub(crate) fn runs_on_the_controller(tool_name: &str) -> bool {
    tool_name.starts_with("aegis.edge.fleet.")
}

impl BuiltinToolDefinition {
    const fn new(name: &'static str, description: &'static str) -> Self {
        Self {
            name,
            description,
            skip_judge: false,
            edge_executor: false,
            fleet_capable: false,
            requires_approval: false,
            read_only: false,
            operator_only: false,
        }
    }

    /// Mark a tool that only reads (P1).
    const fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }

    const fn skip_judge(mut self) -> Self {
        self.skip_judge = true;
        self
    }

    const fn fleet_capable(mut self) -> Self {
        self.fleet_capable = true;
        self
    }

    /// Mark a tool only an operator may use: refused at dispatch to every
    /// other caller, and never granted in one click.
    const fn operator_only(mut self) -> Self {
        self.operator_only = true;
        self
    }

    /// Mark an outbound tool for the approval gate (AEGIS ADR-126 D1).
    const fn requires_approval(mut self) -> Self {
        self.requires_approval = true;
        self
    }

    /// Look up a definition by name, if present in the registry.
    pub(crate) fn lookup(name: &str) -> Option<&'static BuiltinToolDefinition> {
        BUILTIN_TOOL_DEFINITIONS.iter().find(|d| d.name == name)
    }
}

/// The builtin tool a workflow's landing step is dispatched as (AEGIS
/// ADR-141 F8): gated by the person's approval as `aegis.git.push` is, and
/// listed to no agent.
pub const LAND_TOOL: &str = "aegis.git.land";

/// The builtin tool a carbon-forge run's landing is dispatched as (AEGIS
/// ADR-147 C5): gated by the person's approval as `aegis.git.land` is, and
/// listed to no agent.
pub const TREE_LAND_TOOL: &str = "aegis.tree.land";

/// The builtin tool a carbon-deploy run's push of its tree's git archive is
/// dispatched as (AEGIS ADR-149 C2): a crossing of the boundary, gated by
/// the person's approval as `aegis.tree.land` is, and listed to no agent.
pub const ARCHIVE_PUSH_TOOL: &str = "aegis.archive.push";

/// Canonical registry of all builtin tool dispatchers. Single source of
/// truth — the daemon startup and every other consumer derives its data
/// from this slice.
/// The tool family of each builtin, the part before the first dot, read
/// from the catalogue (AEGIS ADR-137 R2).
pub fn builtin_families() -> Vec<String> {
    let mut names = Vec::new();
    for definition in BUILTIN_TOOL_DEFINITIONS {
        let family = definition.name.split('.').next().unwrap_or(definition.name);
        if !names.iter().any(|have: &String| have == family) {
            names.push(family.to_string());
        }
    }
    names
}

/// Whether `family` is the part before the dot of a builtin tool.
pub fn is_builtin_family(family: &str) -> bool {
    builtin_families().iter().any(|have| have == family)
}

const BUILTIN_TOOL_DEFINITIONS: &[BuiltinToolDefinition] = &[
    BuiltinToolDefinition::new("cmd.run", "Runs a program inside the agent's container. `command` is the program, found on PATH; no shell runs unless you name one. `args` are that program's arguments: to run a shell line, use command \"sh\" and args [\"-c\", \"<line>\"]."),
    BuiltinToolDefinition::new("fs.read", "Read the contents of a file at the given POSIX path from the mounted Workspace volume.").skip_judge(),
    BuiltinToolDefinition::new("fs.write", "Write content to a file at the given POSIX path in the Workspace volume. Automatically creates missing parent directories."),
    BuiltinToolDefinition::new("fs.list", "List the contents of a directory in the Workspace volume.").skip_judge(),
    BuiltinToolDefinition::new("fs.create_dir", "Creates a new directory along with any necessary parent directories."),
    BuiltinToolDefinition::new("fs.delete", "Deletes a file or directory."),
    BuiltinToolDefinition::new("fs.edit", "Performs an exact string replacement in a file."),
    BuiltinToolDefinition::new("fs.multi_edit", "Performs multiple sequential string replacements in a file."),
    BuiltinToolDefinition::new("fs.grep", "Recursively searches for a regex pattern within files in a given directory.").skip_judge(),
    BuiltinToolDefinition::new("fs.glob", "Recursively matches files against a glob pattern.").skip_judge(),
    BuiltinToolDefinition::new("fs.search", "Search the files under path for needle, plain text and not a pattern. With no path it searches the run's repository, or /workspace when the run holds none or several. A needle with no capital letters matches any case. Optional: exact_case, whole_word, file_type (an extension such as rs), include_ignored. Ignored files, build output, dependency folders and lock files are skipped unless include_ignored is true. Results are grouped by file and ranked: definitions, then source, then tests, then generated files; at most 40 lines are shown, with a count of the rest, and every path is one fs.read takes as written. Two or more words also find declarations named or commented with those words. Use it to find where something is; use fs.read to read around a result.").skip_judge(),
    BuiltinToolDefinition::new("web.search", "Performs an internet search query.").skip_judge(),
    BuiltinToolDefinition::new("web.fetch", "Fetches content from a URL, optionally converting HTML to Markdown. Returns at most 50,000 characters of the page per call: a longer page comes back cut, with truncated, total_chars, next_offset and a notice, and the offset argument reads on.").skip_judge(),
    BuiltinToolDefinition::new("mail.draft", "Saves a plain-text message as a draft in a connected mailbox's Drafts folder, optionally as a reply in a thread. Sends nothing."),
    BuiltinToolDefinition::new("mail.send", "Sends a plain-text message from a connected mailbox to the addresses in to and cc, with up to 10 of the person's own files attached (20 MiB together), then saves a copy in its Sent folder. Waits for the person's approval, which shows each attached file's name and size, before anything is sent; a file changed after the approval is not sent.").requires_approval(),
    BuiltinToolDefinition::new("mail.reply", "Replies in a thread of a connected mailbox: sends a plain-text message to the addresses in to and cc, threaded to the thread's newest message, with up to 10 of the person's own files attached (20 MiB together), then saves a copy in its Sent folder. Waits for the person's approval, which shows each attached file's name and size, before anything is sent; a file changed after the approval is not sent.").requires_approval(),
    BuiltinToolDefinition::new("mail.list", "Lists threads in one folder of a connected mailbox that match a query, newest first: the inbox by default, or by folder its Sent, Drafts, Trash, Archive or all its mail. Answers each thread's id, subject, participants, latest date, message count, unread count, flag and labels, and the folder read. Marks nothing as read.").skip_judge(),
    BuiltinToolDefinition::new("mail.read", "Reads one thread in one folder of a connected mailbox: the inbox by default, or by folder its Sent, Drafts, Trash, Archive or all its mail. Answers every message of the thread in that folder, oldest first, with its uid, headers, flags, labels, plain-text body and attachments (each by name, type, size and part number, which mail.attachment saves), and the folder read; a thread's id is the same in every folder. Marks nothing as read.").skip_judge(),
    BuiltinToolDefinition::new("aegis.image.generate", "Generates images from a text prompt with one of the node's image generation models and saves each as an image file named by its type (.jpg, .png or .webp): inside a run in its workspace under /workspace/generated/, recorded as a file the run produced; from a conversation in your attachments under generated/. Answers each file's volume, path, type and size."),
    BuiltinToolDefinition::new("mail.attachment", "Saves one attachment of a message in a connected mailbox to your files: the message by its uid in one folder (the inbox by default) and the attachment by its part number, both as mail.read answered them. Answers the saved file's volume, path, name, type, size and SHA-256, and the text of a short text attachment. Marks nothing as read and changes nothing in the mailbox.").skip_judge(),
    BuiltinToolDefinition::new("mail.label", "Adds or removes labels on every message of a thread in a connected mailbox's inbox, flags or unflags it, and marks it read or unread."),
    BuiltinToolDefinition::new("mail.delete", "Moves every message of a thread in a connected mailbox's inbox to its Trash folder; deletes nothing permanently. Waits for the person's approval before anything is moved.").requires_approval(),
    BuiltinToolDefinition::new("mail.archive", "Archives a thread of a connected mailbox: moves every message of the thread in its inbox to its Archive folder (on a server that keeps all mail in one folder, to that folder), so the thread leaves the inbox and stays in the mailbox; deletes nothing. Waits for the person's approval before anything is moved.").requires_approval(),
    BuiltinToolDefinition::new("mail.forward", "Forwards a thread of a connected mailbox, or one message of it, from one folder (the inbox by default): sends the messages as attachments, each whole as it arrived, after an optional plain-text note, to the addresses in to and cc, with up to 10 of the person's own files attached (20 MiB together), then saves a copy in its Sent folder. At most 20 messages, 20 MiB together. Waits for the person's approval, which shows the recipients, the subject, the note and each forwarded message's sender, subject and date, before anything is sent.").requires_approval(),
    BuiltinToolDefinition::new("calendar.calendars", "Lists the calendars of a connected calendar account: each calendar's id, name, description, colour where given, and whether the account may write to it. Changes nothing.").skip_judge(),
    BuiltinToolDefinition::new("calendar.list", "Lists the events of one calendar of a connected calendar account in a window of at most 92 days (by default now and the seven days on), by start: repeating events as their occurrences, each with its id, title, times, location, organiser, attendees and their answers, and status. Changes nothing.").skip_judge(),
    BuiltinToolDefinition::new("calendar.read", "Reads one event of a calendar of a connected calendar account: everything calendar.list answers, its description, its start and end as written with their time zone, and its etag. Changes nothing.").skip_judge(),
    BuiltinToolDefinition::new("calendar.create", "Creates an event on one calendar of a connected calendar account: its title, start and end (RFC 3339 times with an offset, written in UTC, or dates YYYY-MM-DD for an all-day event), and optionally a description, a location and up to 50 attendees, with the account as organiser. Attendees may be sent an invitation or an update by the calendar's server. Waits for the person's approval before anything is changed.").requires_approval(),
    BuiltinToolDefinition::new("calendar.update", "Changes an event of a calendar of a connected calendar account that the account organises: only the title, start, end, description, location or attendees given; attendees given replace the list. A repeating event cannot be changed. Attendees may be sent an invitation or an update by the calendar's server. Waits for the person's approval before anything is changed.").requires_approval(),
    BuiltinToolDefinition::new("calendar.delete", "Deletes an event of a calendar of a connected calendar account that the account organises. A repeating event cannot be deleted. Waits for the person's approval before anything is changed.").requires_approval(),
    BuiltinToolDefinition::new("calendar.respond", "Answers an invitation to an event of a calendar of a connected calendar account: accepted, declined or tentative, as the account's attendee answer. Waits for the person's approval before anything is changed.").requires_approval(),
    BuiltinToolDefinition::new("aegis.git.list", "Lists the caller's git repository bindings (redacted): each binding's id, repository URL, ref, state and label. A workflow run on a repository names a binding by its id in repositories.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.git.status", "Shows one of your run's repositories: its work branch, whether the tree is clean or changed, and the commit HEAD is on.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.git.diff", "Shows the changes in one of your run's repositories as a unified diff: unstaged by default, or what is staged.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.git.commit", "Stages every change in one of your run's repositories and commits it on the run's work branch."),
    BuiltinToolDefinition::new("aegis.git.push", "Pushes the run's work branch of one of your run's repositories to its origin, never with force. Only that branch is pushed. Waits for the person's approval before anything is pushed.").requires_approval(),
    BuiltinToolDefinition::new("aegis.git.land", "Lands a workflow run's work branch on its repository's branch as a fast-forward: pushes the work branch to its origin, then the branch, never with force. Answered only for a workflow's own landing step, after the person's approval.").requires_approval(),
    BuiltinToolDefinition::new("aegis.tree.land", "Lands a carbon-forge run's lane on its Carbon Forge tree as one changeset. Answered only for a workflow's own landing step, after the person's approval.").requires_approval(),
    BuiltinToolDefinition::new("aegis.archive.push", "Queues the push of a carbon-deploy run's Carbon Forge tree's git archive to its remote. Answered only for a workflow's own push step, after the person's approval.").requires_approval(),
    BuiltinToolDefinition::new("aegis.schema.get", "Returns the canonical JSON Schema for a manifest kind (agent or workflow).").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.schema.validate", "Validates a manifest YAML string against its canonical JSON Schema.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.agent.create", "Parses, validates, and deploys an Agent manifest to the registry.").skip_judge(),
    BuiltinToolDefinition::new("aegis.agent.list", "Lists currently deployed agents and metadata.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.agent.update", "Updates an existing Agent manifest in the registry.").skip_judge(),
    BuiltinToolDefinition::new("aegis.agent.export", "Exports an Agent manifest by name.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.agent.generate", "Generates an Agent manifest from a natural-language intent."),
    BuiltinToolDefinition::new("aegis.agent.logs", "Retrieve agent-level activity log snapshot.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.agent.search", "Semantic search over deployed agents by natural-language query.").read_only().skip_judge(),
    // AEGIS ADR-148 A2: nothing is deleted; a version leaves its tenant's
    // lists by archive and comes back by unarchive.
    BuiltinToolDefinition::new("aegis.agent.archive", "Archives one of your agents' versions: it leaves your lists and can no longer start, and nothing is deleted.").skip_judge(),
    BuiltinToolDefinition::new("aegis.agent.unarchive", "Unarchives one of your agents' archived versions, so it is listed and starts again.").skip_judge(),
    BuiltinToolDefinition::new("aegis.agent.versions", "Lists every version of an agent by name, each with its status (active or archived) and scope.").read_only().skip_judge(),
    // AEGIS ADR-148, Update of 2026-12-16; security-audits/020: an agent's
    // scope changes to or from global by an operator alone.
    BuiltinToolDefinition::new("aegis.agent.promote", "Promotes one of your agents to global scope, where every tenant can run it. Only an operator may."),
    BuiltinToolDefinition::new("aegis.agent.demote", "Demotes a global agent to tenant scope. Only an operator may."),
    BuiltinToolDefinition::new("aegis.workflow.create", "Checks a workflow manifest at once (it parses, has no cycle, and its judges exist), then starts a run that judges it and registers it on pass. Answers at once with that run's execution_id; the workflow is not registered yet. Call aegis.workflow.wait with that execution_id and timeout_seconds 45, again while it answers timed_out: true. When the run ends, its blackboard's outcome is created, with the workflow's name and version, or not_created, with the reason.").skip_judge(),
    BuiltinToolDefinition::new("aegis.workflow.list", "Lists currently registered workflows and metadata.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.workflow.validate", "Validate a workflow manifest against the schema.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.workflow.update", "Updates an existing Workflow manifest in the registry.").skip_judge(),
    BuiltinToolDefinition::new("aegis.workflow.export", "Exports a Workflow manifest by name.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.workflow.run", "Executes a registered workflow by name with optional input parameters."),
    BuiltinToolDefinition::new("aegis.workflow.generate", "Generates a Workflow manifest from a natural-language objective."),
    BuiltinToolDefinition::new("aegis.workflow.logs", "Returns paginated workflow execution events, or what one step printed, also while it runs.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.workflow.wait", "Polls a workflow execution until it reaches a terminal state and returns the result.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.workflow.cancel", "Cancel one running workflow execution by its id. The person's goal stays open, so you can start the corrected run next. To end the whole request, call aegis.goal.cancel.").skip_judge(),
    BuiltinToolDefinition::new("aegis.workflow.signal", "Send human input response to a paused workflow execution.").skip_judge(),
    BuiltinToolDefinition::new("aegis.workflow.remove", "Remove a workflow execution record.").skip_judge(),
    BuiltinToolDefinition::new("aegis.workflow.promote", "Promotes one of your workflows to global scope, where every tenant can run it. Only an operator may."),
    BuiltinToolDefinition::new("aegis.workflow.demote", "Demotes a global workflow to tenant scope. Only an operator may."),
    BuiltinToolDefinition::new("aegis.workflow.executions.list", "Lists workflow executions, optionally filtered.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.workflow.executions.get", "Returns details of a specific workflow execution.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.workflow.executions.archive", "Archives a workflow execution that has ended: it leaves the lists, and its record and log stay readable by its id. Cancel a running one first.").skip_judge(),
    BuiltinToolDefinition::new("aegis.workflow.executions.unarchive", "Brings an archived workflow execution back into the lists.").skip_judge(),
    BuiltinToolDefinition::new("aegis.workflow.status", "Returns current status of a workflow execution.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.workflow.search", "Semantic search over registered workflows.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.workflow.archive", "Archives one of your workflows' versions: it leaves your lists and can no longer run, and nothing is deleted.").skip_judge(),
    BuiltinToolDefinition::new("aegis.workflow.unarchive", "Unarchives one of your workflows' archived versions, so it is listed and runs again.").skip_judge(),
    BuiltinToolDefinition::new("aegis.workflow.versions", "Lists every version of a workflow by name, each with its status (active or archived) and scope.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.task.execute", "Starts a new agent execution (task) by agent UUID or name."),
    BuiltinToolDefinition::new("aegis.task.status", "Returns the current status and output of an execution by UUID.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.task.list", "Lists recent executions, optionally filtered by agent.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.task.cancel", "Cancel one running agent execution by its id. The person's goal stays open, so you can start the corrected execution next. To end the whole request, call aegis.goal.cancel."),
    BuiltinToolDefinition::new("aegis.task.remove", "Removes a completed or failed execution record by UUID."),
    BuiltinToolDefinition::new("aegis.task.archive", "Archives an agent execution that has ended: it leaves the lists, and its record and log stay readable by its id. Cancel a running one first.").skip_judge(),
    BuiltinToolDefinition::new("aegis.task.unarchive", "Brings an archived agent execution back into the lists.").skip_judge(),
    BuiltinToolDefinition::new("aegis.task.logs", "Returns paginated execution events for a task by UUID.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.task.wait", "Polls an execution until it reaches a terminal state and returns the result.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.agent.wait", "Alias for aegis.task.wait. Blocks until an agent execution completes.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.schedule.create", "Creates a schedule that starts an agent or a workflow as you, once at a time (at) or on a recurrence (cron, timezone, jitter_seconds). Anything a run would send waits for your approval."),
    BuiltinToolDefinition::new("aegis.schedule.list", "Lists your schedules with their state, next run and last run.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.schedule.get", "Returns one of your schedules by schedule_id, with its state, next run and last run.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.schedule.update", "Updates a schedule by schedule_id: only the fields given, and its time (at or recurrence) replaced when one is given."),
    BuiltinToolDefinition::new("aegis.schedule.pause", "Pauses a schedule by schedule_id: it starts nothing until it is resumed."),
    BuiltinToolDefinition::new("aegis.schedule.resume", "Resumes a paused schedule by schedule_id."),
    BuiltinToolDefinition::new("aegis.schedule.run_now", "Starts one run of a schedule now by schedule_id, whether it is active or paused, as its timed runs start; refused while its last run is still running."),
    BuiltinToolDefinition::new("aegis.schedule.delete", "Deletes a schedule by schedule_id. The runs it started are kept."),
    BuiltinToolDefinition::new("aegis.host_state.create", "Registers a HostState manifest (manifest_yaml): the declared state of a set of edge hosts, an ordered list of resources (files, directories, packages, services, users, groups, sysctls, firewall rules, guarded commands, Podman pods) and the edge target it applies to. Validated first; every problem is reported."),
    BuiltinToolDefinition::new("aegis.host_state.update", "Registers a new version of a HostState by name, from manifest_yaml; the previous version is archived."),
    BuiltinToolDefinition::new("aegis.host_state.get", "Returns a HostState by name: its active version, target and manifest, and every stored version without its text. `version` reads an older stored version instead; `against` also answers what changed from that version to the one returned.").skip_judge(),
    BuiltinToolDefinition::new("aegis.host_state.list", "Lists the tenant's active HostStates.").skip_judge(),
    BuiltinToolDefinition::new("aegis.host_state.validate", "Checks a HostState manifest (manifest_yaml) and reports every problem, registering nothing.").skip_judge(),
    BuiltinToolDefinition::new("aegis.host_state.plan", "Plans a HostState by name: each target edge reports, per resource, what it would change, and changes nothing. Until you approve an apply of this version for a host, its commands are not sent there and are answered as not checked.").skip_judge(),
    BuiltinToolDefinition::new("aegis.host_state.apply", "Applies a HostState by name: each target edge, one at a time, converges to it and reports per resource ok, changed or failed. Stops at the first edge that fails. Waits for your approval.").requires_approval(),
    BuiltinToolDefinition::new("aegis.host_state.archive", "Archives a HostState by name; its history is kept."),
    BuiltinToolDefinition::new("aegis.provider_state.list", "Lists the workspace's active ProviderStates: declared objects at a provider (Cloudflare DNS records and load balancers, or any provider registered on an MCP server).").skip_judge(),
    BuiltinToolDefinition::new("aegis.provider_state.get", "Returns a ProviderState by name: its active version, provider and manifest, and every stored version without its text. `version` reads an older stored version instead; `against` also answers what changed from that version to the one returned.").skip_judge(),
    BuiltinToolDefinition::new("aegis.provider_state.create", "Registers a ProviderState manifest (manifest_yaml): spec.provider names a provider registration of the workspace, spec.resources the ordered objects, each with an id and one of that provider's kinds. Validated first; every problem is reported."),
    BuiltinToolDefinition::new("aegis.provider_state.update", "Registers a new version of a ProviderState by name, from manifest_yaml; the previous version is archived."),
    BuiltinToolDefinition::new("aegis.provider_state.archive", "Archives a ProviderState by name; its history is kept. Nothing at the provider is changed."),
    BuiltinToolDefinition::new("aegis.provider_state.validate", "Checks a ProviderState manifest (manifest_yaml) against the workspace's provider registrations and reports every problem, registering nothing.").skip_judge(),
    BuiltinToolDefinition::new("aegis.provider_state.plan", "Plans a ProviderState by name: each resource is read at its provider and reported ok or changed with what would change. Changes nothing. Through a provider registration of your workspace's own, a version is read once you approved an apply of it; until then each resource is answered as not checked.").skip_judge(),
    BuiltinToolDefinition::new("aegis.provider_state.apply", "Applies a ProviderState by name: each resource, in order, is written at its provider only where it differs, reported ok, changed or failed; stops at the first failure. Waits for your approval.").requires_approval(),
    BuiltinToolDefinition::new("aegis.provider_state.provider.list", "Lists the provider registrations a ProviderState may name: the platform's and the workspace's own, each with its MCP server and resource kinds.").skip_judge(),
    BuiltinToolDefinition::new("aegis.provider_state.provider.get", "Returns a provider registration by name: its MCP server and how each resource kind maps to the server's tools.").skip_judge(),
    BuiltinToolDefinition::new("aegis.provider_state.provider.put", "Stores the workspace's provider registration (registration: name, server, kinds), replacing one of that name. Each kind maps to the server's tools (mode tools: identity, read, create, update, delete), to the operations of a REST API your workspace stored at the gateway (mode tools with api, and no server), or to its code tool with a built-in generator (mode code). A platform registration's name is not taken."),
    BuiltinToolDefinition::new("aegis.provider_state.provider.delete", "Removes the workspace's provider registration by name, unless an active ProviderState names it. A platform registration is not removed."),
    BuiltinToolDefinition::new("aegis.edge.spoke.register", "Registers a spoke: a host one of your hub edges reaches over SSH, with its address, SSH user, pinned host key and the path#field of its SSH private key in your host-state secrets. The hub must be one of your edges declaring ssh-hub, and is given that key when it reaches the host. Waits for your approval.").requires_approval(),
    BuiltinToolDefinition::new("aegis.edge.spoke.list", "Lists your spokes: each with its hub, address, user, pinned host key, key path and the daemon it runs.").skip_judge(),
    BuiltinToolDefinition::new("aegis.edge.spoke.get", "Returns one of your spokes by spoke_id.").skip_judge(),
    BuiltinToolDefinition::new("aegis.edge.spoke.delete", "Removes one of your spokes by spoke_id. The host itself is not touched."),
    BuiltinToolDefinition::new("aegis.edge.ring.declare", "Declares a hub ring over your hub edges (name, members in ring order, optional grace_seconds and hold_seconds, default 120 and 600): each member is reached by the one before it, the first by the last. Refused, with every reason, unless each member is one of your edges declaring ssh-hub and already a spoke of every other member's hub."),
    BuiltinToolDefinition::new("aegis.edge.ring.list", "Lists your hub rings: each with its members in order, and for each member whether the ring counts it live and the hub that reaches it now.").skip_judge(),
    BuiltinToolDefinition::new("aegis.edge.ring.get", "Returns one of your hub rings by ring_id, with each member's live state and the hub that reaches it now.").skip_judge(),
    BuiltinToolDefinition::new("aegis.edge.ring.delete", "Removes one of your hub rings by ring_id. Its members stay hubs and spokes; only the ring's healing stops."),
    BuiltinToolDefinition::new("aegis.edge.enrollment.issue", "Adds a new edge host to your workspace (issued_to names the host). Only a person can, on Zaru's Edge Hosts page: called by an agent it issues no token and answers where that page is, for you to pass on."),
    BuiltinToolDefinition::new("aegis.edge.host.update", "Renames one of your enrolled edges by node_id (name) and sets its tags: tags replaces them, add_tags and remove_tags change them."),
    BuiltinToolDefinition::new("aegis.edge.host.revoke", "Revokes one of your enrolled edges by node_id: its record is removed and its connection closed. The host itself is not touched."),
    BuiltinToolDefinition::new("aegis.edge.group.create", "Creates an edge group in your workspace: a name, a selector over your edges (os, arch, tools, labels, tags) and optional pinned_members by node id."),
    BuiltinToolDefinition::new("aegis.edge.group.update", "Changes one of your edge groups by group_id: its name, selector or pinned_members, each only when given."),
    BuiltinToolDefinition::new("aegis.edge.group.delete", "Removes one of your edge groups by group_id. Its edges are not touched."),
    BuiltinToolDefinition::new("aegis.edge.spoke.bootstrap", "Bootstraps a spoke by spoke_id: its hub installs the edge daemon release (an https url and its sha256) there and enrolls it in your workspace, as a hub when ssh_hub is true. Waits for your approval.").requires_approval(),
    BuiltinToolDefinition::new("aegis.edge.daemon.release", "Installs an edge daemon release (an https url and its sha256) on every host the target names, one at a time, each by a hub that is not the daemon being replaced; stops at the first failure. Waits for your approval.").requires_approval(),
    BuiltinToolDefinition::new("aegis.secret.write", "Stores a secret's field in your workspace's vault: the workspace store (secrets/<path>, which a workflow step names as ((secret.PATH#FIELD))) or the host-state store (host-states/<path>, which a host state or a spoke names as path#field). Waits for your approval on every write; you see the path, the field, the value's length (a short one only as fewer than 16 bytes) and, for a value sent encrypted, the SHA-256 of its encrypted form, never the value, which is never logged, returned or read back.").requires_approval(),
    BuiltinToolDefinition::new("aegis.secret.list", "Lists the secrets one level under a path in your workspace's vault (the workspace or host-state store), and the field names of the secret at that path: names only, never a value.").skip_judge(),
    BuiltinToolDefinition::new("aegis.secret.delete", "Removes a secret's field, or the whole secret when no field is named, from your workspace's vault. Waits for your approval on every delete.").requires_approval(),
    BuiltinToolDefinition::new("aegis.identity.list", "Lists your workspace's workload identities: the OIDC issuers it trusts (a CI system such as GitHub Actions) and the bindings under each, the claims a token must match and the profile, security context and vault paths it acts through. No secret is held in them.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.identity.issuer.put", "Trusts an OIDC issuer in your workspace, or replaces the one of the same issuer URL: its JWKS URL on the issuer's own host, its kind (github or generic), the audience its tokens must carry (your API origin's /tenants/<workspace id>), its algorithms (RS256, ES256) and its tokens' longest life. Waits for your approval on every change; a team's managers alone may make one.").requires_approval(),
    BuiltinToolDefinition::new("aegis.identity.issuer.delete", "Stops trusting an OIDC issuer of your workspace, by its issuer URL, once it has no bindings. Waits for your approval on every change; a team's managers alone may make one.").requires_approval(),
    BuiltinToolDefinition::new("aegis.identity.binding.put", "Binds the claims of an issuer's tokens to a profile, a security context and the vault paths an identity carrying them may read, or replaces the binding of the same name. A GitHub binding matches the numeric repository_id and repository_owner_id and a ref or environment; any other issuer's matches sub. Waits for your approval on every change; a team's managers alone may make one.").requires_approval(),
    BuiltinToolDefinition::new("aegis.identity.binding.delete", "Removes a binding of one of your workspace's issuers, by the issuer URL and the binding's name. Waits for your approval on every change; a team's managers alone may make one.").requires_approval(),
    BuiltinToolDefinition::new("aegis.publish.binding.list", "Lists your workspace's publish bindings: for each Carbon tree, the registry and the destination prefix its trunk and cut pipeline runs push images under, and the vault path of the push credential. No secret is shown.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.publish.binding.put", "Lets the image builds of one Carbon tree's trunk and cut pipeline runs push to a registry, or replaces the binding of the same name: the tree by its instance_id, workspace_id and tree_id, the registry (host[/namespace], e.g. ghcr.io/100monkeys-ai), the destination prefix its images are pushed under (ending in '/'), and the vault path in your workspace's secrets whose username and password fields are the push credential. Until a tree has one, nothing its runs build is pushed. Waits for your approval on every change; a team's managers alone may make one.").requires_approval(),
    BuiltinToolDefinition::new("aegis.publish.binding.delete", "Removes one of your workspace's publish bindings by name: the tree's runs push nothing more. Waits for your approval on every change; a team's managers alone may make one.").requires_approval(),
    BuiltinToolDefinition::new("aegis.environment.list", "Lists your workspace's deploy environments: for each, its reviewers, wait timer, what may deploy to it, the secret paths that are its own, and the last runs that entered it. No secret is shown.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.environment.put", "Creates a deploy environment a workflow state names in its `environment`, or replaces the one of the same name: its reviewers, any one of whom lets a run in, its wait timer, what may deploy to it (trunk, cut:<glob>, lane:<glob>) and the secret paths only a state in it reads. Until an environment exists, a state naming it does not run. Waits for your approval on every change; a team's managers alone may make one.").requires_approval(),
    BuiltinToolDefinition::new("aegis.environment.delete", "Removes one of your workspace's deploy environments by name: a state naming it no longer runs, and its secret paths are its own no more. Waits for your approval on every change; a team's managers alone may make one.").requires_approval(),
    BuiltinToolDefinition::new("aegis.schedule.runs", "Lists a schedule's runs by schedule_id, newest first: each time it fired, its outcome and the execution it started.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.execute.intent", "Starts the intent-to-execution pipeline: discovers or generates an agent, writes code, executes in a container, and returns the formatted result."),
    BuiltinToolDefinition::new("aegis.execute.status", "Returns the current status of an intent-to-execution pipeline run.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.execute.wait", "Alias for aegis.workflow.wait. Blocks until pipeline execution completes.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.tools.list", "List all MCP tools available to your security context with pagination and optional source/category filtering.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.tools.search", "Search for MCP tools by keyword, name pattern, source, category, or tags. Give at least one of them; aegis.tools.list answers every tool. Returns tools matching your query within your security context.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.system.info", "Returns system version, status, and capabilities.").skip_judge().operator_only(),
    BuiltinToolDefinition::new("aegis.system.config", "Returns the current node configuration.").skip_judge().operator_only(),
    BuiltinToolDefinition::new("aegis.runtime.list", "List all supported standard runtime environments (language/version pairs). Call this before creating an agent manifest to ensure the declared runtime is valid.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.execution.file", "Read a file from a completed execution's workspace volume. Use this to retrieve output files after an agent or task execution finishes. Given volume_id, it reads the file from that volume of yours, such as an image aegis.image.generate saved.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.attachment.read", "Read the contents of a file attached to a chat message. Returns the file content (UTF-8 text or base64-encoded bytes for binary), MIME type, size, and SHA-256 digest. Tenant-scoped and read-only.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.edge.facts", "Reads facts of your workspace's edge hosts and changes nothing: for each host the target names, its basics and the groups you ask for, such as memory, disks, containers, units, ports or certificates. It takes no command and no path. A host whose own edge is away is read through its hub. A group that cannot be read says why, and the others still answer. A host that nothing reaches is named with the reason. Each host has a minute to answer, and a second read is refused while one of your workspace still runs.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.edge.fleet.list", "Resolve an edge fleet target (selector / group / @node / all) and return the matched node ids without dispatching. Resolves only nodes in the caller's own tenant.").skip_judge(),
    BuiltinToolDefinition::new("aegis.edge.fleet.invoke", "Dispatch a tool to a fleet of edge daemons (selector / group / @node / all) under a dispatch policy (mode, failure_policy, require_min_targets, deadline_secs). Answers once the run ends: each host's outcome and output (of a long one its beginning and end, with a line that says how much is missing), the hosts skipped, and the reason when it was cancelled. Fleet-capable. Waits for your approval.").skip_judge().fleet_capable().requires_approval(),
    BuiltinToolDefinition::new("aegis.edge.fleet.cancel", "Cancel an in-flight fleet operation by fleet_command_id.").skip_judge(),
    BuiltinToolDefinition::new("aegis.approval.status", "Returns the status of a tool call that waited for its user's approval (approval_pending, approved_once, approved_always, denied, expired, auto_allowed, auto_denied) and, once it ran, its result. Only the call's own user can read it.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.goal.create", "Hold the user's request as a goal that the executions started for it are bound to. Called by the turn, never by a model.").skip_judge(),
    BuiltinToolDefinition::new("aegis.goal.evaluate", "Judge the goal after an execution turn with the built-in judge agent goal-judge, and answer whether a round is granted. Blocks at most 45 s, answering judging until the verdict is in. Called by the turn, never by a model.").skip_judge(),
    BuiltinToolDefinition::new("aegis.goal.status", "The goal, its bound executions with their states, and every verdict. Read-only.").read_only().skip_judge(),
    BuiltinToolDefinition::new("aegis.goal.cancel", "End the person's whole request: no further round, every execution still running for it cancelled, and the goal closed cancelled with the reason given. Call it only when the person asks to stop. To stop one execution and go on, cancel that execution instead.").skip_judge(),
    BuiltinToolDefinition::new("aegis.document.render", "Render a document from Markdown or plain text into a file the person downloads: pdf, docx, html or md. Answers the file's path, size_bytes and format, and the execution_id that holds it; give that id to aegis.execution.file to read the file.").skip_judge(),
];

impl ToolRouter {
    /// Returns the canonical list of all builtin tool dispatchers.
    /// This is the single source of truth — the daemon startup and
    /// all other consumers derive their dispatcher list from here.
    pub fn builtin_dispatchers() -> Vec<BuiltinDispatcherConfig> {
        BUILTIN_TOOL_DEFINITIONS
            .iter()
            .map(|def| BuiltinDispatcherConfig {
                name: def.name.to_string(),
                description: def.description.to_string(),
                enabled: true,
                capabilities: vec![crate::domain::node_config::CapabilityConfig {
                    name: def.name.to_string(),
                    skip_judge: def.skip_judge,
                    requires_approval: def.requires_approval,
                    binding_argument: None,
                    version_argument: None,
                    approval_summary: None,
                }],
                api_key: None,
            })
            .collect()
    }

    /// Returns `true` for any builtin workflow / execute tool currently
    /// present in the canonical registry. Derived from
    /// `BUILTIN_TOOL_DEFINITIONS`, restricted to the `aegis.workflow.` and
    /// `aegis.execute.` prefixes so the gate semantically matches the
    /// pre-consolidation behavior: only registered workflow / execute
    /// tools are considered supported here.
    fn is_supported_builtin_workflow_tool(tool_name: &str) -> bool {
        if !tool_name.starts_with("aegis.workflow.") && !tool_name.starts_with("aegis.execute.") {
            return false;
        }
        BuiltinToolDefinition::lookup(tool_name).is_some()
    }

    fn should_advertise_builtin_tool(tool_name: &str) -> bool {
        // AEGIS ADR-141 F8: a landing is a workflow's own step, listed to
        // no agent.
        if tool_name == LAND_TOOL || tool_name == TREE_LAND_TOOL || tool_name == ARCHIVE_PUSH_TOOL {
            return false;
        }
        if tool_name.starts_with("aegis.workflow.") || tool_name.starts_with("aegis.execute.") {
            return Self::is_supported_builtin_workflow_tool(tool_name);
        }

        true
    }

    pub fn new(builtin_dispatchers: Vec<BuiltinDispatcherConfig>) -> Self {
        Self {
            builtin_dispatchers,
            tool_capabilities: Vec::new(),
        }
    }

    /// The entries of `spec.tool_capabilities`, which gate and describe to
    /// the approval gate the tools they match (AEGIS ADR-126 D1).
    pub fn with_tool_capabilities(mut self, entries: &[ToolCapabilityConfig]) -> Self {
        self.tool_capabilities = entries.to_vec();
        self
    }

    /// List the builtin tools with their metadata.
    pub async fn list_tools(&self) -> anyhow::Result<Vec<ToolMetadata>> {
        let mut all_tools = Vec::new();

        for dispatcher in &self.builtin_dispatchers {
            for cap in &dispatcher.capabilities {
                if !Self::should_advertise_builtin_tool(&cap.name) {
                    continue;
                }

                let registry_def = BuiltinToolDefinition::lookup(&cap.name);
                let executor = registry_def
                    .filter(|d| d.edge_executor)
                    .map(|_| "edge".to_string());
                let fleet_capable = registry_def.is_some_and(|d| d.fleet_capable);
                all_tools.push(ToolMetadata {
                    name: cap.name.clone(),
                    description: dispatcher.description.clone(),
                    input_schema: Self::schema_for_builtin(&cap.name),
                    executor,
                    fleet_capable,
                });
            }
        }

        // Reconciliation pass: ensure every advertisable builtin tool appears in the
        // output even when the builtin_dispatchers vec does not include it (e.g. the
        // daemon was constructed with a partial dispatcher list).
        let existing_names: std::collections::HashSet<String> =
            all_tools.iter().map(|t| t.name.clone()).collect();
        for def in BUILTIN_TOOL_DEFINITIONS {
            if !Self::should_advertise_builtin_tool(def.name) {
                continue;
            }
            if existing_names.contains(def.name) {
                continue;
            }
            let executor = if def.edge_executor {
                Some("edge".to_string())
            } else {
                None
            };
            all_tools.push(ToolMetadata {
                name: def.name.to_string(),
                description: def.description.to_string(),
                input_schema: Self::schema_for_builtin(def.name),
                executor,
                fleet_capable: def.fleet_capable,
            });
        }

        Ok(all_tools)
    }

    /// The input schema of the builtin tool `tool_name`; `None` for a tool
    /// that is no builtin.
    pub(crate) fn builtin_input_schema(tool_name: &str) -> Option<Value> {
        BuiltinToolDefinition::lookup(tool_name).map(|d| Self::schema_for_builtin(d.name))
    }

    /// Returns the canonical JSON Schema for a builtin tool by name.
    /// Falls back to a bare `{"type": "object"}` for unknown tools.
    fn schema_for_builtin(tool_name: &str) -> Value {
        match tool_name {
            "cmd.run" => Self::schema_cmd_run(),
            "fs.read" => Self::schema_fs_read(),
            "fs.write" => Self::schema_fs_write(),
            "fs.list" => Self::schema_fs_list(),
            "fs.create_dir" => Self::schema_fs_create_dir(),
            "fs.delete" => Self::schema_fs_delete(),
            "fs.edit" => Self::schema_fs_edit(),
            "fs.multi_edit" => Self::schema_fs_multi_edit(),
            "fs.grep" => Self::schema_fs_grep(),
            "fs.glob" => Self::schema_fs_glob(),
            "fs.search" => Self::schema_fs_search(),
            "web.search" => Self::schema_web_search(),
            "web.fetch" => Self::schema_web_fetch(),
            "mail.draft" => Self::schema_mail_outbound(OutboundShape::Draft),
            "mail.send" => Self::schema_mail_outbound(OutboundShape::Send),
            "mail.reply" => Self::schema_mail_outbound(OutboundShape::Reply),
            "mail.list" => Self::schema_mail_list(),
            "mail.read" => Self::schema_mail_read(),
            "mail.label" => Self::schema_mail_label(),
            "mail.delete" => Self::schema_mail_delete(),
            "mail.archive" => Self::schema_mail_archive(),
            "mail.attachment" => Self::schema_mail_attachment(),
            "aegis.image.generate" => Self::schema_aegis_image_generate(),
            "mail.forward" => Self::schema_mail_forward(),
            "calendar.calendars" => Self::schema_calendar(CalendarShape::Calendars),
            "calendar.list" => Self::schema_calendar(CalendarShape::List),
            "calendar.read" => Self::schema_calendar(CalendarShape::Read),
            "calendar.create" => Self::schema_calendar_write(CalendarShape::Create),
            "calendar.update" => Self::schema_calendar_write(CalendarShape::Update),
            "calendar.delete" => Self::schema_calendar_write(CalendarShape::Delete),
            "calendar.respond" => Self::schema_calendar_write(CalendarShape::Respond),
            "aegis.git.list" => Self::schema_aegis_git_list(),
            "aegis.git.status" => Self::schema_aegis_git(false, false),
            "aegis.git.diff" => Self::schema_aegis_git(false, true),
            "aegis.git.commit" => Self::schema_aegis_git(true, false),
            "aegis.git.push" => Self::schema_aegis_git(false, false),
            "aegis.git.land" => Self::schema_aegis_git(false, false),
            "aegis.tree.land" => Self::schema_aegis_tree_land(),
            "aegis.archive.push" => Self::schema_aegis_archive_push(),
            "aegis.schema.get" => Self::schema_aegis_schema_get(),
            "aegis.schema.validate" => Self::schema_aegis_schema_validate(),
            "aegis.agent.create" => Self::schema_aegis_agent_create(),
            "aegis.agent.list" => Self::schema_aegis_agent_list(),
            "aegis.agent.update" => Self::schema_aegis_agent_update(),
            "aegis.agent.export" => Self::schema_aegis_agent_export(),
            "aegis.agent.generate" => Self::schema_aegis_agent_generate(),
            "aegis.agent.logs" => Self::schema_aegis_agent_logs(),
            "aegis.workflow.list" => Self::schema_aegis_workflow_list(),
            "aegis.workflow.validate" => Self::schema_aegis_workflow_validate(),
            "aegis.workflow.update" => Self::schema_aegis_workflow_update(),
            "aegis.workflow.export" => Self::schema_aegis_workflow_export(),
            "aegis.workflow.run" => Self::schema_aegis_workflow_run(),
            "aegis.workflow.executions.list" => Self::schema_aegis_workflow_executions_list(),
            "aegis.workflow.executions.get" => Self::schema_aegis_workflow_executions_get(),
            "aegis.workflow.executions.archive"
            | "aegis.workflow.executions.unarchive"
            | "aegis.task.archive"
            | "aegis.task.unarchive" => Self::schema_run_archive(),
            "aegis.workflow.status" => Self::schema_aegis_workflow_status(),
            "aegis.workflow.generate" => Self::schema_aegis_workflow_generate(),
            "aegis.workflow.wait" => Self::schema_aegis_workflow_wait(),
            "aegis.workflow.cancel" => Self::schema_aegis_workflow_cancel(),
            "aegis.workflow.signal" => Self::schema_aegis_workflow_signal(),
            "aegis.workflow.remove" => Self::schema_aegis_workflow_remove(),
            "aegis.workflow.promote" => Self::schema_aegis_workflow_promote(),
            "aegis.agent.archive" | "aegis.agent.unarchive" => Self::schema_status_change("agent"),
            "aegis.workflow.archive" | "aegis.workflow.unarchive" => {
                Self::schema_status_change("workflow")
            }
            "aegis.agent.versions" => Self::schema_versions("agent"),
            "aegis.workflow.versions" => Self::schema_versions("workflow"),
            "aegis.workflow.demote" => Self::schema_aegis_workflow_demote(),
            "aegis.agent.promote" => Self::schema_scope_change("agent", "promote", "global"),
            "aegis.agent.demote" => Self::schema_scope_change("agent", "demote", "tenant"),
            "aegis.execute.intent" => Self::schema_aegis_execute_intent(),
            "aegis.execute.status" => Self::schema_aegis_execute_status(),
            "aegis.execute.wait" => Self::schema_aegis_execute_wait(),
            "aegis.task.execute" => Self::schema_aegis_task_execute(),
            "aegis.task.status" => Self::schema_aegis_task_status(),
            "aegis.task.wait" => Self::schema_aegis_task_wait(),
            "aegis.agent.wait" => Self::schema_aegis_agent_wait(),
            "aegis.task.logs" => Self::schema_aegis_task_logs(),
            "aegis.workflow.logs" => Self::schema_aegis_workflow_logs(),
            "aegis.task.list" => Self::schema_aegis_task_list(),
            "aegis.task.cancel" => Self::schema_aegis_task_cancel(),
            "aegis.task.remove" => Self::schema_aegis_task_remove(),
            "aegis.schedule.create" => Self::schema_aegis_schedule_write(true),
            "aegis.schedule.update" => Self::schema_aegis_schedule_write(false),
            "aegis.schedule.list" => json!({ "type": "object", "properties": {} }),
            "aegis.host_state.list" => json!({ "type": "object", "properties": {} }),
            "aegis.host_state.create" | "aegis.host_state.validate" => json!({
                "type": "object",
                "properties": {
                    "manifest_yaml": { "type": "string", "description": "A HostState manifest: apiVersion 100monkeys.ai/v1, kind HostState, metadata.name, spec.target, spec.resources." }
                },
                "required": ["manifest_yaml"]
            }),
            "aegis.host_state.update" => json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "The HostState's name; the manifest must name it too." },
                    "manifest_yaml": { "type": "string", "description": "The new version's manifest." }
                },
                "required": ["name", "manifest_yaml"]
            }),
            "aegis.host_state.plan" | "aegis.host_state.apply" => json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "The HostState's name." },
                    "verbosity": { "type": "string", "enum": ["normal", "detailed"], "description": "`normal`, the default, names what differs in each resource; `detailed` also says what was found equal and how long each took. A secret's value is never shown." }
                },
                "required": ["name"]
            }),
            "aegis.host_state.get" => json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "The HostState's name." },
                    "version": { "type": "integer", "minimum": 1, "description": "The number of a stored version, to read that one instead of the active one. An archived HostState is read only this way." },
                    "against": { "type": "integer", "minimum": 1, "description": "The number of a stored version to compare with: `compared` then says, line by line, what changed from it to the version returned." }
                },
                "required": ["name"]
            }),
            "aegis.host_state.archive" => json!({
                "type": "object",
                "properties": { "name": { "type": "string", "description": "The HostState's name." } },
                "required": ["name"]
            }),
            "aegis.provider_state.list" | "aegis.provider_state.provider.list" => {
                json!({ "type": "object", "properties": {} })
            }
            "aegis.provider_state.create" | "aegis.provider_state.validate" => json!({
                "type": "object",
                "properties": {
                    "manifest_yaml": { "type": "string", "description": "A ProviderState manifest: apiVersion 100monkeys.ai/v1, kind ProviderState, metadata.name, spec.provider (a provider registration's name), spec.resources." }
                },
                "required": ["manifest_yaml"]
            }),
            "aegis.provider_state.update" => json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "The ProviderState's name; the manifest must name it too." },
                    "manifest_yaml": { "type": "string", "description": "The new version's manifest." }
                },
                "required": ["name", "manifest_yaml"]
            }),
            "aegis.provider_state.plan" | "aegis.provider_state.apply" => json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "The ProviderState's name." },
                    "connection": { "type": "string", "description": "The id of your App connection, only for a provider whose registration names the connection github-app; a call without it answers which of yours would fit. Leave it out for every other provider." },
                    "verbosity": { "type": "string", "enum": ["normal", "detailed"], "description": "`normal`, the default, names what differs in each resource; `detailed` also says what was found equal and how long each took. A secret's value is never shown." }
                },
                "required": ["name"]
            }),
            "aegis.provider_state.get" => json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "The ProviderState's name." },
                    "version": { "type": "integer", "minimum": 1, "description": "The number of a stored version, to read that one instead of the active one. An archived ProviderState is read only this way." },
                    "against": { "type": "integer", "minimum": 1, "description": "The number of a stored version to compare with: `compared` then says, line by line, what changed from it to the version returned." }
                },
                "required": ["name"]
            }),
            "aegis.provider_state.archive" => json!({
                "type": "object",
                "properties": { "name": { "type": "string", "description": "The ProviderState's name." } },
                "required": ["name"]
            }),
            "aegis.provider_state.provider.get" | "aegis.provider_state.provider.delete" => json!({
                "type": "object",
                "properties": { "name": { "type": "string", "description": "The provider registration's name." } },
                "required": ["name"]
            }),
            "aegis.provider_state.provider.put" => json!({
                "type": "object",
                "properties": {
                    "registration": {
                        "type": "object",
                        "description": "The registration: name (what spec.provider names), server (the MCP server, a platform server or your own; left out when every kind has an api), description, and kinds: each {kind, mode: \"tools\", api?, identity: [fields], required?: [fields every state declares], slash?: [fields whose value may hold a slash in the path], read, create, update?, delete?, shape?} or {kind, mode: \"code\", tool, generator}. api is the id of a REST API your workspace stored at the gateway; read, create, update and delete are then its operationIds, an identity field or fixed argument named like a path parameter fills the path, and shape.absent can only be {\"status\": 404}. shape is for a server whose tools do not take the resource's own fields: {args?: fixed read and delete arguments, object?: the object as the server holds it, each {\"$field\": name} standing for a resource field, object_argument?: the write tools' argument taking that object as JSON text, absent?: what a failed read's structured content holds when the object is missing, as {\"code\": 404}}.",
                        "properties": {
                            "name": { "type": "string" },
                            "server": { "type": "string" },
                            "description": { "type": "string" },
                            "kinds": { "type": "array", "items": { "type": "object" } }
                        },
                        "required": ["name", "kinds"]
                    }
                },
                "required": ["registration"]
            }),
            "aegis.edge.spoke.register" => Self::schema_aegis_edge_spoke_register(),
            "aegis.edge.spoke.list" | "aegis.edge.ring.list" => {
                json!({ "type": "object", "properties": {} })
            }
            "aegis.edge.ring.declare" => json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "The ring's name, unique in your workspace." },
                    "members": { "type": "array", "items": { "type": "string" }, "description": "Your hub edges' node ids, in ring order: each is reached by the one before it, the first by the last." },
                    "grace_seconds": { "type": "integer", "description": "How long a member's hub is down before its predecessor reaches it. Default 120." },
                    "hold_seconds": { "type": "integer", "description": "How long a hub is back before it reaches its member again. Default 600." }
                },
                "required": ["name", "members"]
            }),
            "aegis.edge.ring.get" => json!({
                "type": "object",
                "properties": { "ring_id": { "type": "string", "description": "The ring's id." } },
                "required": ["ring_id"]
            }),
            "aegis.edge.ring.delete" => json!({
                "type": "object",
                "properties": { "ring_id": { "type": "string", "description": "The ring's id." } },
                "required": ["ring_id"]
            }),
            "aegis.edge.enrollment.issue" => json!({
                "type": "object",
                "properties": {
                    "issued_to": { "type": "string", "description": "The host the token is for, as its enrollment record names it." },
                    "runs_builds": { "type": "boolean", "description": "Whether the host runs your workspace's builds. It then needs a rootless container engine." },
                    "labels": { "type": "array", "items": { "type": "string" }, "description": "What a pipeline picks the host by, up to 16. They become its tags." }
                },
                "required": ["issued_to"]
            }),
            "aegis.edge.host.update" => json!({
                "type": "object",
                "properties": {
                    "node_id": { "type": "string", "description": "The edge's node id." },
                    "name": { "type": "string", "description": "Its new display name." },
                    "tags": { "type": "array", "items": { "type": "string" }, "description": "Its tags, replacing the ones it has." },
                    "add_tags": { "type": "array", "items": { "type": "string" }, "description": "Tags to add." },
                    "remove_tags": { "type": "array", "items": { "type": "string" }, "description": "Tags to remove." }
                },
                "required": ["node_id"]
            }),
            "aegis.edge.host.revoke" => json!({
                "type": "object",
                "properties": { "node_id": { "type": "string", "description": "The edge's node id." } },
                "required": ["node_id"]
            }),
            "aegis.edge.group.create" => json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "The group's name, unique in your workspace." },
                    "selector": { "type": "object", "description": "The edges it holds: os, arch, tools, labels, tags; an omitted field matches all." },
                    "pinned_members": { "type": "array", "items": { "type": "string" }, "description": "Node ids it holds whatever the selector says." }
                },
                "required": ["name", "selector"]
            }),
            "aegis.edge.group.update" => json!({
                "type": "object",
                "properties": {
                    "group_id": { "type": "string", "description": "The group's id." },
                    "name": { "type": "string", "description": "Its new name." },
                    "selector": { "type": "object", "description": "Its new selector." },
                    "pinned_members": { "type": "array", "items": { "type": "string" }, "description": "Its new pinned node ids." }
                },
                "required": ["group_id"]
            }),
            "aegis.edge.group.delete" => json!({
                "type": "object",
                "properties": { "group_id": { "type": "string", "description": "The group's id." } },
                "required": ["group_id"]
            }),
            "aegis.edge.spoke.get" | "aegis.edge.spoke.delete" => json!({
                "type": "object",
                "properties": { "spoke_id": { "type": "string", "description": "The spoke's id." } },
                "required": ["spoke_id"]
            }),
            "aegis.edge.spoke.bootstrap" => json!({
                "type": "object",
                "properties": {
                    "spoke_id": { "type": "string", "description": "The spoke to bootstrap." },
                    "release": Self::schema_daemon_release(),
                    "ssh_hub": { "type": "boolean", "description": "Bootstrap the spoke as a hub: its configuration declares ssh-hub and its host-admin context allows ssh.*. Default false." }
                },
                "required": ["spoke_id", "release"]
            }),
            "aegis.secret.write" => json!({
                "type": "object",
                "properties": {
                    "store": { "type": "string", "enum": ["workspace", "host_state"], "description": "workspace: secrets/<path>, named by a workflow step as ((secret.PATH#FIELD)). host_state: host-states/<path>, named by a host state or a spoke as path#field." },
                    "path": { "type": "string", "description": "The secret's path: segments of letters, digits, '-', '_' or '.', joined by '/'." },
                    "field": { "type": "string", "description": "The field: letters, digits, '-' or '_'. The secret's other fields are kept." },
                    "value": { "type": "string", "description": "The value, at most 64 KiB. Held only until you answer the approval; never logged, returned or read back." }
                },
                "required": ["store", "path", "field", "value"]
            }),
            "aegis.secret.list" => json!({
                "type": "object",
                "properties": {
                    "store": { "type": "string", "enum": ["workspace", "host_state"], "description": "Which store." },
                    "path": { "type": "string", "description": "Optional: the path to list under, and whose field names to answer; the store's top by default." }
                },
                "required": ["store"]
            }),
            "aegis.secret.delete" => json!({
                "type": "object",
                "properties": {
                    "store": { "type": "string", "enum": ["workspace", "host_state"], "description": "Which store." },
                    "path": { "type": "string", "description": "The secret's path." },
                    "field": { "type": "string", "description": "Optional: the one field to remove; the whole secret by default." }
                },
                "required": ["store", "path"]
            }),
            "aegis.identity.list" => json!({ "type": "object", "properties": {} }),
            "aegis.identity.issuer.put" => json!({
                "type": "object",
                "properties": {
                    "issuer": { "type": "string", "description": "The exact iss of the issuer's tokens, an https URL, e.g. https://token.actions.githubusercontent.com." },
                    "name": { "type": "string", "description": "Your label for it: letters, digits, '-', '_' or '.'." },
                    "jwks_url": { "type": "string", "description": "Where its signing keys are published: https, on the issuer's own host." },
                    "kind": { "type": "string", "enum": ["github", "generic"], "description": "github for GitHub Actions; generic for any other issuer, whose bindings match sub." },
                    "audience": { "type": "string", "description": "The exact aud its tokens must carry: your API origin followed by /tenants/<workspace id>." },
                    "algorithms": { "type": "array", "items": { "type": "string", "enum": ["RS256", "ES256"] }, "description": "The signing algorithms accepted." },
                    "max_token_lifetime_seconds": { "type": "integer", "minimum": 1, "maximum": 3600, "description": "The longest its tokens may live. Default 3600." },
                    "run_url_template": { "type": "string", "description": "Optional: an https URL with {claim} placeholders, shown on approval cards." },
                    "status": { "type": "string", "enum": ["active", "disabled"], "description": "Default active." }
                },
                "required": ["issuer", "name", "jwks_url", "kind", "audience", "algorithms"]
            }),
            "aegis.identity.issuer.delete" => json!({
                "type": "object",
                "properties": { "issuer": { "type": "string", "description": "The issuer URL." } },
                "required": ["issuer"]
            }),
            "aegis.identity.binding.put" => json!({
                "type": "object",
                "properties": {
                    "issuer": { "type": "string", "description": "The issuer URL the binding is under." },
                    "name": { "type": "string", "description": "The binding's name: letters, digits, '-', '_' or '.'." },
                    "claim_matches": { "type": "object", "additionalProperties": { "type": ["string", "integer"] }, "description": "Claim name to the exact value a token must carry. GitHub: repository_id, repository_owner_id, and ref or environment. Any other issuer: sub." },
                    "allow_pull_request_refs": { "type": "boolean", "description": "Admit tokens of pull request refs (refs/pull/...). Default false." },
                    "profile": { "type": "string", "description": "The id of an active profile of your workspace, which bounds the identity's tools." },
                    "security_context": { "type": "string", "description": "The one security context its sessions may attest under." },
                    "vault_paths": { "type": "array", "items": { "type": "string" }, "description": "<path>#<field> entries under your workspace's secrets the identity may read." },
                    "token_ttl_seconds": { "type": "integer", "minimum": 60, "maximum": 900, "description": "How long an issued token lives. Default 300." },
                    "status": { "type": "string", "enum": ["active", "disabled"], "description": "Default active." }
                },
                "required": ["issuer", "name", "claim_matches", "profile", "security_context"]
            }),
            "aegis.identity.binding.delete" => json!({
                "type": "object",
                "properties": {
                    "issuer": { "type": "string", "description": "The issuer URL the binding is under." },
                    "name": { "type": "string", "description": "The binding's name." }
                },
                "required": ["issuer", "name"]
            }),
            "aegis.publish.binding.list" => json!({ "type": "object", "properties": {} }),
            "aegis.publish.binding.put" => json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "The binding's name: letters, digits, '-', '_' or '.'." },
                    "instance_id": { "type": "string", "description": "The id of the Carbon Forge instance of the tree." },
                    "workspace_id": { "type": "string", "description": "The id of the Carbon Forge workspace of the tree." },
                    "tree_id": { "type": "string", "description": "The id of the Carbon Forge tree whose pipeline runs may push." },
                    "registry": { "type": "string", "description": "The registry: host[/namespace], with no scheme, e.g. ghcr.io/100monkeys-ai." },
                    "images": { "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 64, "description": "The images the tree may push, each by its whole name in the registry, e.g. aegis-runtime. Give this or destination_prefix. No other name is admitted, longer ones included." },
                    "destination_prefix": { "type": "string", "description": "Instead of images, a folder of the registry, ending in '/', e.g. nuclear-notes/: the tree may push every image in it." },
                    "vault_path": { "type": "string", "description": "A path in your workspace's secrets whose username and password fields are the push credential." },
                    "status": { "type": "string", "enum": ["active", "disabled"], "description": "Default active." }
                },
                "required": ["name", "instance_id", "workspace_id", "tree_id", "registry", "vault_path"]
            }),
            "aegis.publish.binding.delete" => json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "The binding's name." }
                },
                "required": ["name"]
            }),
            "aegis.environment.list" => json!({ "type": "object", "properties": {} }),
            "aegis.environment.put" => json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "The environment's name, as a workflow state's `environment` gives it: letters, digits, '-', '_' or '.'." },
                    "reviewers": { "type": "array", "items": { "type": "string" }, "description": "The user ids of up to 10 people of this workspace who may answer its workloads' calls; any one of them lets a run in. Default none: no one is asked." },
                    "prevent_self_review": { "type": "boolean", "description": "Whether the person who started a run may not review it. Default false." },
                    "wait_minutes": { "type": "integer", "minimum": 0, "maximum": 43200, "description": "How long a run waits from its first arrival. Default 0." },
                    "deploys_from": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "What may deploy to it: trunk, cut:<glob> or lane:<glob>, where * matches any characters." },
                    "secret_paths": { "type": "array", "items": { "type": "string" }, "description": "Paths in your workspace's secrets, each with everything under it, that only a state in this environment reads." },
                    "status": { "type": "string", "enum": ["active", "disabled"], "description": "Default active." }
                },
                "required": ["name", "deploys_from"]
            }),
            "aegis.environment.delete" => json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "The environment's name." }
                },
                "required": ["name"]
            }),
            "aegis.edge.daemon.release" => json!({
                "type": "object",
                "properties": {
                    "target": { "type": "object", "description": "The hosts: { \"Node\": \"<node or spoke id>\" }, { \"Group\": \"<group id>\" }, { \"Selector\": { \"tags\": [...] } } or \"All\". A daemon host is reached through the spoke entry that names its daemon." },
                    "release": Self::schema_daemon_release()
                },
                "required": ["target", "release"]
            }),
            "aegis.schedule.get"
            | "aegis.schedule.pause"
            | "aegis.schedule.resume"
            | "aegis.schedule.run_now"
            | "aegis.schedule.delete" => Self::schema_aegis_schedule_by_id(),
            "aegis.schedule.runs" => Self::schema_aegis_schedule_runs(),
            "aegis.system.info" => Self::schema_aegis_system_info(),
            "aegis.system.config" => Self::schema_aegis_system_config(),
            "aegis.edge.facts" => json!({
                "type": "object",
                "properties": {
                    "target": { "type": ["object", "string"], "description": "The hosts: { \"Node\": \"<node or spoke id>\" }, { \"Group\": \"<group id>\" }, { \"Selector\": { \"tags\": [...] } } or \"All\"." },
                    "groups": { "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 20, "description": "What to read: memory (and swap), load, disks (and inodes), uptime, containers (pod, image, digest, state, health, start), units (those that failed), ports (listening), sysctls (a fixed list, and inside each running pod the first port a program may use without root), certificates (expiry), clock, daemon (version), packages (last change)." },
                    "units": { "type": "array", "items": { "type": "string" }, "maxItems": 20, "description": "With the group units: systemd units to report whatever their state, by name, such as ssh.service." }
                },
                "required": ["target", "groups"]
            }),
            // ADR-117 §D edge fleet system tools.
            "aegis.edge.fleet.list" => Self::schema_aegis_edge_fleet_list(),
            "aegis.edge.fleet.invoke" => Self::schema_aegis_edge_fleet_invoke(),
            "aegis.edge.fleet.cancel" => Self::schema_aegis_edge_fleet_cancel(),
            "aegis.agent.search" => Self::schema_aegis_agent_search(),
            "aegis.workflow.search" => Self::schema_aegis_workflow_search(),
            "aegis.workflow.create" => Self::schema_aegis_workflow_create(),
            "aegis.runtime.list" => Self::schema_aegis_runtime_list(),
            "aegis.execution.file" => Self::schema_aegis_execution_file(),
            "aegis.attachment.read" => Self::schema_aegis_attachment_read(),
            "aegis.approval.status" => Self::schema_aegis_approval_status(),
            "aegis.goal.create" => Self::schema_aegis_goal_create(),
            "aegis.goal.evaluate" => Self::schema_aegis_goal_evaluate(),
            "aegis.goal.status" => Self::schema_aegis_goal_status(),
            "aegis.goal.cancel" => Self::schema_aegis_goal_cancel(),
            "aegis.document.render" => Self::schema_aegis_document_render(),
            "aegis.tools.list" => Self::schema_aegis_tools_list(),
            "aegis.tools.search" => Self::schema_aegis_tools_search(),
            _ => json!({ "type": "object" }),
        }
    }

    /// JSON schema for the `aegis.tools.list` builtin tool.
    fn schema_aegis_tools_list() -> Value {
        json!({
            "type": "object",
            "properties": {
                "offset": {
                    "type": "integer",
                    "description": "How many matching tools to skip. Default: 0."
                },
                "limit": {
                    "type": "integer",
                    "description": "The most tools answered. Default: 50. At most 50, 100, 200 or 200 on the Free, Pro, Business or Enterprise plan."
                },
                "source": {
                    "type": "string",
                    "enum": ["builtin", "mcp_server", "seal_gateway"],
                    "description": "Only tools from this source."
                },
                "category": {
                    "type": "string",
                    "enum": [
                        "agent_management", "workflow_management", "task_management",
                        "schedule_management", "system_management", "schema_validation",
                        "filesystem", "execution", "web_network", "tool_discovery", "external"
                    ],
                    "description": "Only tools of this category."
                },
                "fleet_capable": {
                    "type": "boolean",
                    "description": "Only tools that can, or cannot, run across an edge fleet."
                }
            }
        })
    }

    /// JSON schema for the `aegis.tools.search` builtin tool.
    fn schema_aegis_tools_search() -> Value {
        json!({
            "type": "object",
            "properties": {
                "keyword": {
                    "type": "string",
                    "description": "Text the tool's name or description contains, matched without regard to case."
                },
                "name_pattern": {
                    "type": "string",
                    "description": "A glob over tool names, such as \"fs.*\"."
                },
                "source": {
                    "type": "string",
                    "enum": ["builtin", "mcp_server", "seal_gateway"],
                    "description": "Only tools from this source."
                },
                "category": {
                    "type": "string",
                    "enum": [
                        "agent_management", "workflow_management", "task_management",
                        "system_management", "schema_validation", "filesystem", "execution",
                        "web_network", "tool_discovery", "external"
                    ],
                    "description": "Only tools of this category."
                },
                "tags": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Tags every answered tool carries."
                },
                "fleet_capable": {
                    "type": "boolean",
                    "description": "Only tools that can, or cannot, run across an edge fleet."
                }
            }
        })
    }

    /// JSON schema for the `cmd.run` builtin tool.
    fn schema_cmd_run() -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "The program to run (found on PATH), not a shell line"
                },
                "args": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Arguments passed to the command, as an array of strings, such as [\"-c\", \"echo ok\"] with command \"sh\"."
                },
                "env_additions": {
                    "type": "object",
                    "additionalProperties": { "type": "string" },
                    "description": "Environment variables added for this command, as an object of string values, such as {\"INTENT_INPUTS\": \"{\\\"text\\\": \\\"hello\\\"}\"}. env_additions is an object, not a JSON string."
                },
                "stdin": {
                    "type": "string",
                    "description": "Text written to the command's standard input, which is then closed. Use it to feed a script that reads standard input, such as {\"value\": 43}. Without it the command reads an immediate end of input. At most max_output_bytes bytes."
                },
                "cwd": {
                    "type": "string",
                    "description": "The directory the command runs in, such as /workspace/app. /workspace when absent."
                },
                "timeout_secs": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Seconds the command may run before it is stopped. 600 when absent."
                },
                "max_output_bytes": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "The most bytes of output kept from the command, and the most bytes stdin may hold. 1048576 when absent."
                }
            },
            "required": ["command"]
        })
    }

    /// JSON schema for the `fs.read` builtin tool.
    fn schema_fs_read() -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Absolute or relative POSIX path of the file to read."
                },
                "line_start": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "First line to return, counted from 1. Give line_start, line_end or both to read only those lines (both included); the answer ends with a line naming the range and the file's line count. Omit both to read the whole file."
                },
                "line_end": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Last line to return, included. Without line_start the range starts at line 1; without line_end it runs to the file's last line."
                }
            },
            "required": ["path"]
        })
    }

    /// JSON schema for the `fs.write` builtin tool.
    fn schema_fs_write() -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Absolute or relative POSIX path of the file to write."
                },
                "content": {
                    "type": "string",
                    "description": "String content to write to the file."
                }
            },
            "required": ["path", "content"]
        })
    }

    /// JSON schema for the `fs.list` builtin tool.
    fn schema_fs_list() -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Absolute or relative POSIX path of the directory to list."
                }
            },
            "required": ["path"]
        })
    }

    /// JSON schema for the `fs.create_dir` builtin tool.
    fn schema_fs_create_dir() -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Absolute or relative POSIX path of the directory to create."
                }
            },
            "required": ["path"]
        })
    }

    /// JSON schema for the `fs.delete` builtin tool.
    fn schema_fs_delete() -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Absolute or relative POSIX path of the file or directory to delete."
                },
                "recursive": {
                    "type": "boolean",
                    "description": "Set to true to delete a directory and all its contents."
                }
            },
            "required": ["path"]
        })
    }

    /// JSON schema for the `fs.edit` builtin tool.
    fn schema_fs_edit() -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Absolute or relative POSIX path of the file to edit."
                },
                "target_content": {
                    "type": "string",
                    "description": "Exact string content to find and replace. Must match exactly once."
                },
                "replacement_content": {
                    "type": "string",
                    "description": "New string content to insert in place of target_content."
                }
            },
            "required": ["path", "target_content", "replacement_content"]
        })
    }

    /// JSON schema for the `fs.multi_edit` builtin tool.
    fn schema_fs_multi_edit() -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Absolute or relative POSIX path of the file to edit."
                },
                "edits": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "target_content": { "type": "string" },
                            "replacement_content": { "type": "string" }
                        },
                        "required": ["target_content", "replacement_content"]
                    },
                    "description": "Array of edits to apply sequentially."
                }
            },
            "required": ["path", "edits"]
        })
    }

    /// JSON schema for the `fs.grep` builtin tool.
    fn schema_fs_grep() -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Regex pattern to search for."
                },
                "path": {
                    "type": "string",
                    "description": "Directory path to start the recursive search from."
                }
            },
            "required": ["pattern", "path"]
        })
    }

    /// JSON schema for the `fs.glob` builtin tool.
    fn schema_fs_glob() -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Glob pattern to match files (e.g. *.rs)."
                },
                "path": {
                    "type": "string",
                    "description": "Directory path to start the recursive search from."
                }
            },
            "required": ["pattern", "path"]
        })
    }

    /// JSON schema for the `fs.search` builtin tool (AEGIS ADR-145 S1).
    fn schema_fs_search() -> Value {
        json!({
            "type": "object",
            "properties": {
                "needle": {
                    "type": "string",
                    "description": "The text to search for, plain text and not a pattern."
                },
                "path": {
                    "type": "string",
                    "description": "The folder or file to search. Omit it to search the run's repository."
                },
                "exact_case": {
                    "type": "boolean",
                    "description": "Match the needle's case exactly, even when it has no capital letter."
                },
                "whole_word": {
                    "type": "boolean",
                    "description": "Match only where the needle is not part of a longer word."
                },
                "file_type": {
                    "type": "string",
                    "description": "Search only files with this extension, such as rs."
                },
                "include_ignored": {
                    "type": "boolean",
                    "description": "Also search ignored files, build output, dependency folders and lock files."
                }
            },
            "required": ["needle"]
        })
    }

    /// JSON schema for the `web.search` builtin tool.
    fn schema_web_search() -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Search query."
                }
            },
            "required": ["query"]
        })
    }

    /// JSON schema for the `web.fetch` builtin tool.
    fn schema_web_fetch() -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": {
                    "type": "string",
                    "description": "URL to fetch content from."
                },
                "offset": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Character position in the page to start from (default 0). One call returns at most 50,000 characters; when the page is longer the result says truncated, total_chars and next_offset, and calling again with the same url and offset set to next_offset reads the next part."
                }
            },
            "required": ["url"]
        })
    }

    /// JSON schema for the outbound mail tools (AEGIS ADR-125's Update of
    /// 2026-10-07 (3) clause 13): a message given in full, `to` and `cc`
    /// lists of addresses (no `bcc`), a one-line `subject` and a plain-text
    /// `body`; `mail.reply` and an optional `mail.draft` name a thread.
    fn schema_mail_outbound(shape: OutboundShape) -> Value {
        let mut properties = serde_json::Map::new();
        properties.insert(
            "mailbox".to_string(),
            json!({"type": "string", "description": "The id of one of your mailboxes; it may be left out when you have one mailbox connected."}),
        );
        if shape != OutboundShape::Send {
            let description = if shape == OutboundShape::Reply {
                "A thread id mail.list answered; the reply goes to its newest message."
            } else {
                "A thread id mail.list answered, to save the draft as a reply to its newest message."
            };
            properties.insert(
                "thread_id".to_string(),
                json!({"type": "string", "description": description}),
            );
        }
        let min_to = if shape == OutboundShape::Draft { 0 } else { 1 };
        properties.insert(
            "to".to_string(),
            json!({
                "type": "array",
                "items": {"type": "string"},
                "minItems": min_to,
                "maxItems": 50,
                "description": "The recipients' email addresses, such as ann@example.com; to and cc together hold at most 50."
            }),
        );
        properties.insert(
            "cc".to_string(),
            json!({
                "type": "array",
                "items": {"type": "string"},
                "maxItems": 50,
                "description": "Further recipients' email addresses, copied; to and cc together hold at most 50."
            }),
        );
        let subject = if shape == OutboundShape::Reply {
            "One line of at most 998 characters, usually the thread's subject with Re: before it."
        } else {
            "One line of at most 998 characters."
        };
        properties.insert(
            "subject".to_string(),
            json!({"type": "string", "maxLength": 998, "description": subject}),
        );
        properties.insert(
            "body".to_string(),
            json!({
                "type": "string",
                "maxLength": 100000,
                "description": "The message as plain text, at most 100000 characters."
            }),
        );
        if shape != OutboundShape::Draft {
            properties.insert("attachments".to_string(), Self::schema_mail_files());
        }
        let required: Vec<&str> = match shape {
            OutboundShape::Draft => vec!["body"],
            OutboundShape::Send => vec!["to", "subject", "body"],
            OutboundShape::Reply => vec!["thread_id", "to", "subject", "body"],
        };
        json!({"type": "object", "properties": properties, "required": required})
    }

    /// The `attachments` the tools that send take (AEGIS ADR-125's Update
    /// of 2026-10-08 (5) clause 32).
    fn schema_mail_files() -> Value {
        json!({
            "type": "array",
            "maxItems": 10,
            "items": {
                "type": "object",
                "properties": {
                    "volume_id": {"type": "string", "description": "The id of one of the person's own volumes holding the file."},
                    "path": {"type": "string", "description": "The file's path in that volume."}
                },
                "required": ["volume_id", "path"]
            },
            "description": "Files of the person's own to attach, at most 10 and 20 MiB together, each by its volume_id and path, such as an uploaded file's reference or one mail.attachment saved."
        })
    }

    /// JSON schema for the `mail.forward` builtin tool (AEGIS ADR-125's
    /// Update of 2026-10-08 (5) clause 34). `forwarded` and `message_uids`
    /// are not offered: the admission writes them before the gate.
    fn schema_mail_forward() -> Value {
        json!({
            "type": "object",
            "properties": {
                "mailbox": {
                    "type": "string",
                    "description": "The id of one of your mailboxes; it may be left out when you have one mailbox connected."
                },
                "folder": {
                    "type": "string",
                    "enum": ["inbox", "sent", "drafts", "trash", "archive", "all"],
                    "description": "Which folder the thread is in: inbox (the default), sent, drafts, trash, archive, or all your mail where the server keeps such a folder."
                },
                "thread_id": {
                    "type": "string",
                    "description": "A thread id mail.list answered; every message of it in that folder is forwarded, at most 20."
                },
                "message_uid": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "One message of the thread to forward alone, by its uid as mail.read answered it in that folder."
                },
                "to": {
                    "type": "array",
                    "items": {"type": "string"},
                    "minItems": 1,
                    "maxItems": 50,
                    "description": "The recipients' email addresses, such as ann@example.com; to and cc together hold at most 50."
                },
                "cc": {
                    "type": "array",
                    "items": {"type": "string"},
                    "maxItems": 50,
                    "description": "Further recipients' email addresses, copied; to and cc together hold at most 50."
                },
                "subject": {
                    "type": "string",
                    "maxLength": 998,
                    "description": "One line of at most 998 characters; without it the subject is Fwd: and the oldest forwarded message's subject."
                },
                "note": {
                    "type": "string",
                    "maxLength": 100000,
                    "description": "A note as plain text before the forwarded messages, at most 100000 characters."
                },
                "attachments": Self::schema_mail_files()
            },
            "required": ["thread_id", "to"]
        })
    }

    /// JSON schema for the calendar read tools (AEGIS ADR-138 K6). Every
    /// one takes `account`; a run with chosen accounts lists it as their
    /// names' `enum` instead.
    fn schema_calendar(shape: CalendarShape) -> Value {
        let mut properties = serde_json::Map::new();
        properties.insert(
            "account".to_string(),
            json!({
                "type": "string",
                "description": "The id of one of your calendar accounts; it may be left out when you have one calendar account connected."
            }),
        );
        let mut required: Vec<&str> = Vec::new();
        if matches!(shape, CalendarShape::List | CalendarShape::Read) {
            properties.insert(
                "calendar_id".to_string(),
                json!({
                    "type": "string",
                    "description": "One of the calendar_id values calendar.calendars answers for this account, or primary for the account's own calendar; any other value is refused."
                }),
            );
            required.push("calendar_id");
        }
        if matches!(shape, CalendarShape::List) {
            properties.insert(
                "start".to_string(),
                json!({
                    "type": "string",
                    "description": "The window's start, an RFC 3339 time with an offset (default now)."
                }),
            );
            properties.insert(
                "end".to_string(),
                json!({
                    "type": "string",
                    "description": "The window's end, an RFC 3339 time with an offset after start and at most 92 days on (default seven days after start)."
                }),
            );
            properties.insert(
                "query".to_string(),
                json!({
                    "type": "string",
                    "description": "Words an event's title, location or description contains."
                }),
            );
            properties.insert(
                "limit".to_string(),
                json!({
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 100,
                    "description": "The most events to answer (default 50); truncated says when there were more."
                }),
            );
        }
        if matches!(shape, CalendarShape::Read) {
            properties.insert(
                "event_id".to_string(),
                json!({
                    "type": "string",
                    "description": "An event_id calendar.list answered."
                }),
            );
            required.push("event_id");
        }
        json!({"type": "object", "properties": properties, "required": required})
    }

    /// JSON schema for the calendar writes (AEGIS ADR-138 K6, K7a). Every
    /// one takes `account` and `calendar_id`; update, delete and respond an
    /// `event_id`. The values the admission reads from the event before the
    /// gate (`current_title`, `current_start`, `will_be_emptied`, and for
    /// delete and respond
    /// `title`, `start`, `end`, `attendees`, `organizer`, `repeats`) are not
    /// offered.
    fn schema_calendar_write(shape: CalendarShape) -> Value {
        let mut properties = serde_json::Map::new();
        properties.insert(
            "account".to_string(),
            json!({
                "type": "string",
                "description": "The id of one of your calendar accounts; it may be left out when you have one calendar account connected."
            }),
        );
        properties.insert(
            "calendar_id".to_string(),
            json!({
                "type": "string",
                "description": "One of the calendar_id values calendar.calendars answers for this account, or primary for the account's own calendar; any other value is refused."
            }),
        );
        let mut required = vec!["calendar_id"];
        if shape != CalendarShape::Create {
            properties.insert(
                "event_id".to_string(),
                json!({
                    "type": "string",
                    "description": "An event_id calendar.list answered."
                }),
            );
            required.push("event_id");
        }
        if matches!(shape, CalendarShape::Create | CalendarShape::Update) {
            properties.insert(
                "title".to_string(),
                json!({
                    "type": "string",
                    "maxLength": 1000,
                    "description": "The event's title: one line of at most 1000 characters."
                }),
            );
            properties.insert(
                "start".to_string(),
                json!({
                    "type": "string",
                    "description": "When the event starts: an RFC 3339 time with an offset, or a date YYYY-MM-DD for an all-day event."
                }),
            );
            properties.insert(
                "end".to_string(),
                json!({
                    "type": "string",
                    "description": "When the event ends, after start and of the same form: an RFC 3339 time with an offset, or the date after an all-day event's last day."
                }),
            );
            properties.insert(
                "description".to_string(),
                json!({
                    "type": "string",
                    "maxLength": 32000,
                    "description": "Plain text of at most 32000 characters."
                }),
            );
            properties.insert(
                "location".to_string(),
                json!({
                    "type": "string",
                    "description": "Where the event takes place."
                }),
            );
            properties.insert(
                "attendees".to_string(),
                json!({
                    "type": "array",
                    "items": {"type": "string"},
                    "maxItems": 50,
                    "description": if shape == CalendarShape::Create {
                        "Up to 50 email addresses to invite."
                    } else {
                        "Up to 50 email addresses: the event's attendees replaced by these; an empty list removes them all."
                    }
                }),
            );
        }
        if shape == CalendarShape::Create {
            required.extend(["title", "start", "end"]);
        }
        if shape == CalendarShape::Respond {
            properties.insert(
                "response".to_string(),
                json!({
                    "type": "string",
                    "enum": ["accepted", "declined", "tentative"],
                    "description": "The account's answer to the invitation."
                }),
            );
            required.push("response");
        }
        json!({"type": "object", "properties": properties, "required": required})
    }

    /// JSON schema for the `mail.list` builtin tool.
    fn schema_mail_list() -> Value {
        json!({
            "type": "object",
            "properties": {
                "mailbox": {
                    "type": "string",
                    "description": "The id of one of your mailboxes; it may be left out when you have one mailbox connected."
                },
                "folder": {
                    "type": "string",
                    "enum": ["inbox", "sent", "drafts", "trash", "archive", "all"],
                    "description": "Which folder: inbox (the default), sent, drafts, trash, archive, or all your mail where the server keeps such a folder."
                },
                "query": {
                    "type": "string",
                    "description": "Words a message's headers or body contain."
                },
                "from": {
                    "type": "string",
                    "description": "Part of the sender's name or address."
                },
                "unread_only": {
                    "type": "boolean",
                    "description": "Only threads with an unread message matching (default false)."
                },
                "flagged_only": {
                    "type": "boolean",
                    "description": "Only flagged messages (default false)."
                },
                "since": {
                    "type": "string",
                    "description": "Only messages received on or after this date, written YYYY-MM-DD."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 50,
                    "description": "The most threads to answer (default 20). The 200 newest matching messages are grouped into threads; truncated says when there were more."
                }
            },
            "required": []
        })
    }

    /// JSON schema for the `mail.read` builtin tool.
    fn schema_mail_read() -> Value {
        json!({
            "type": "object",
            "properties": {
                "mailbox": {
                    "type": "string",
                    "description": "The id of one of your mailboxes; it may be left out when you have one mailbox connected."
                },
                "folder": {
                    "type": "string",
                    "enum": ["inbox", "sent", "drafts", "trash", "archive", "all"],
                    "description": "Which folder: inbox (the default), sent, drafts, trash, archive, or all your mail where the server keeps such a folder."
                },
                "thread_id": {
                    "type": "string",
                    "description": "A thread id mail.list answered."
                }
            },
            "required": ["thread_id"]
        })
    }

    /// JSON schema for the `aegis.image.generate` builtin tool (AEGIS ADR-143
    /// I2): the prompt, and optionally the image generation alias, the size
    /// and how many images, 1 to 4.
    fn schema_aegis_image_generate() -> Value {
        json!({
            "type": "object",
            "properties": {
                "prompt": {
                    "type": "string",
                    "description": "What the image shows."
                },
                "alias": {
                    "type": "string",
                    "description": "Optional: which of the node's image generation models; the node's first by default."
                },
                "size": {
                    "type": "string",
                    "description": "Optional: the image's size as <width>x<height>, such as 1024x1024; the model's default otherwise. Accepted and not sent to a model that takes no size (flux-1-schnell), which answers at its own size."
                },
                "count": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 4,
                    "description": "Optional: how many images, 1 to 4; one by default."
                }
            },
            "required": ["prompt"]
        })
    }

    /// JSON schema for the `mail.attachment` builtin tool (AEGIS ADR-125's
    /// Update of 2026-10-08 (5) clause 31).
    fn schema_mail_attachment() -> Value {
        json!({
            "type": "object",
            "properties": {
                "mailbox": {
                    "type": "string",
                    "description": "The id of one of your mailboxes; it may be left out when you have one mailbox connected."
                },
                "folder": {
                    "type": "string",
                    "enum": ["inbox", "sent", "drafts", "trash", "archive", "all"],
                    "description": "Which folder the message is in: inbox (the default), sent, drafts, trash, archive, or all your mail where the server keeps such a folder."
                },
                "uid": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "The message's uid as mail.read answered it in that folder."
                },
                "part": {
                    "type": "string",
                    "pattern": "^[1-9][0-9]*(\\.[1-9][0-9]*)*$",
                    "description": "The attachment's part number as mail.read answered it, such as 2 or 1.2."
                }
            },
            "required": ["uid", "part"]
        })
    }

    /// JSON schema for the `mail.delete` builtin tool (AEGIS ADR-125's
    /// Update of 2026-10-08 (4) clause 17). `subject` and `from` are not
    /// offered: the admission writes them before the gate.
    fn schema_mail_delete() -> Value {
        json!({
            "type": "object",
            "properties": {
                "mailbox": {
                    "type": "string",
                    "description": "The id of one of your mailboxes; it may be left out when you have one mailbox connected."
                },
                "thread_id": {
                    "type": "string",
                    "description": "A thread id mail.list answered; every message of it in the inbox when you ask moves to Trash."
                }
            },
            "required": ["thread_id"]
        })
    }

    /// JSON schema for the `mail.archive` builtin tool (AEGIS ADR-125's
    /// Update of 2026-10-08 (5) clause 27). `subject` and `from` are not
    /// offered: the admission writes them before the gate.
    fn schema_mail_archive() -> Value {
        json!({
            "type": "object",
            "properties": {
                "mailbox": {
                    "type": "string",
                    "description": "The id of one of your mailboxes; it may be left out when you have one mailbox connected."
                },
                "thread_id": {
                    "type": "string",
                    "description": "A thread id mail.list answered; every message of it in the inbox moves to the Archive folder."
                }
            },
            "required": ["thread_id"]
        })
    }

    /// JSON schema for the `mail.label` builtin tool.
    fn schema_mail_label() -> Value {
        json!({
            "type": "object",
            "properties": {
                "mailbox": {
                    "type": "string",
                    "description": "The id of one of your mailboxes; it may be left out when you have one mailbox connected."
                },
                "thread_id": {
                    "type": "string",
                    "description": "A thread id mail.list answered."
                },
                "add": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Labels to add to every message of the thread, such as zaru/triaged: up to 64 characters, no spaces."
                },
                "remove": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Labels to remove from every message of the thread."
                },
                "flagged": {
                    "type": "boolean",
                    "description": "true flags every message of the thread, false unflags it; leave it out to keep the flag as it is."
                },
                "seen": {
                    "type": "boolean",
                    "description": "true marks every message of the thread read, false marks it unread; leave it out to keep it as it is."
                }
            },
            "required": ["thread_id"]
        })
    }

    /// JSON schema for the `aegis.git.*` builtin tools (AEGIS ADR-136 G7,
    /// G7a): inside a run, `repository` names one of the run's repositories
    /// by its label; outside a run, `binding_id` names one of your git
    /// repository bindings. Neither is required, since each caller has one.
    /// `aegis.git.commit` adds `message`, `aegis.git.diff` adds `staged`.
    /// JSON schema for the `aegis.git.list` builtin tool: no arguments; the
    /// caller is the person whose bindings are listed.
    /// AEGIS ADR-147 C5: what the person approves of a tree's landing.
    fn schema_aegis_tree_land() -> Value {
        json!({
            "type": "object",
            "properties": {
                "tree": {"type": "string", "description": "The path of the run's Carbon Forge tree."},
                "lane": {"type": "string", "description": "The run's lane, landed as one changeset."},
                "intent": {"type": "string", "description": "The changeset's intent."}
            },
            "required": ["tree", "lane", "intent"]
        })
    }

    /// AEGIS ADR-149 C2: what the person approves of an archive's push.
    fn schema_aegis_archive_push() -> Value {
        json!({
            "type": "object",
            "properties": {
                "tree": {"type": "string", "description": "The path of the run's Carbon Forge tree, whose git archive is pushed to its remote."}
            },
            "required": ["tree"]
        })
    }

    fn schema_aegis_git_list() -> Value {
        json!({
            "type": "object",
            "properties": {},
            "required": []
        })
    }

    fn schema_aegis_git(message: bool, staged: bool) -> Value {
        let mut properties = serde_json::Map::new();
        properties.insert(
            "repository".to_string(),
            json!({
                "type": "string",
                "description": "Inside a run: the label of one of the run's repositories, mounted at /workspace/<label>. Inside a run that holds one repository it may be left out."
            }),
        );
        properties.insert(
            "binding_id".to_string(),
            json!({
                "type": "string",
                "description": "Outside a run: the id of one of your git repository bindings."
            }),
        );
        let mut required = Vec::new();
        if message {
            properties.insert(
                "message".to_string(),
                json!({"type": "string", "description": "The commit message."}),
            );
            required.push("message");
        }
        if staged {
            properties.insert(
                "staged".to_string(),
                json!({
                    "type": "boolean",
                    "description": "true shows what is staged; leave it out for the changes not yet staged."
                }),
            );
        }
        json!({
            "type": "object",
            "properties": properties,
            "required": required
        })
    }

    /// JSON schema for the `aegis.schema.get` builtin tool.
    fn schema_aegis_schema_get() -> Value {
        json!({
            "type": "object",
            "properties": {
                "key": {
                    "type": "string",
                    "description": "Schema key to retrieve. Supported: \"agent/manifest/v1\", \"workflow/manifest/v1\", \"host-state/manifest/v1\""
                }
            },
            "required": ["key"]
        })
    }

    /// JSON schema for the `aegis.schema.validate` builtin tool.
    fn schema_aegis_schema_validate() -> Value {
        json!({
            "type": "object",
            "properties": {
                "kind": {
                    "type": "string",
                    "description": "Manifest kind to validate against. Supported: \"agent\", \"workflow\", \"host-state\""
                },
                "manifest_yaml": {
                    "type": "string",
                    "description": "Full manifest YAML text to validate against the canonical schema."
                }
            },
            "required": ["kind", "manifest_yaml"]
        })
    }

    /// JSON schema for the `aegis.agent.create` builtin tool.
    fn schema_aegis_agent_create() -> Value {
        json!({
            "type": "object",
            "properties": {
                "manifest_yaml": {
                    "type": "string",
                    "description": "Full Agent manifest YAML to parse, validate, and deploy. Supports spec.type: 'user' (default) | 'system' — declares the agent's execution tier. 'user' agents run within the requesting tenant's context. 'system' agents run in the privileged platform tier with elevated access. Omit to default to 'user'."
                },
                "force": {
                    "type": "boolean",
                    "description": "Overwrite an existing deployed agent with the same name/version."
                }
            },
            "required": ["manifest_yaml"]
        })
    }

    /// JSON schema for the `aegis.agent.list` builtin tool.
    fn schema_aegis_agent_list() -> Value {
        json!({
            "type": "object",
            "properties": {}
        })
    }

    /// JSON schema for the `aegis.agent.update` builtin tool.
    fn schema_aegis_agent_update() -> Value {
        json!({
            "type": "object",
            "properties": {
                "manifest_yaml": {
                    "type": "string",
                    "description": "Full Agent manifest YAML to update an existing agent. Supports spec.type: 'user' (default) | 'system' — declares the agent's execution tier. 'user' agents run within the requesting tenant's context. 'system' agents run in the privileged platform tier with elevated access. Omit to default to 'user'."
                },
                "force": {
                    "type": "boolean",
                    "description": "Overwrite an existing version if it already exists."
                }
            },
            "required": ["manifest_yaml"]
        })
    }

    /// JSON schema for the `aegis.agent.export` builtin tool.
    fn schema_aegis_agent_export() -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Name of the agent to export."
                }
            },
            "required": ["name"]
        })
    }

    /// JSON schema for the `aegis.agent.generate` builtin tool.
    /// A starting tool's schema with its `repositories`: the person's git
    /// repositories for the run, each a binding by its id or a repository by
    /// its URL, whose binding is found or made before the run starts.
    fn with_repositories(mut schema: Value) -> Value {
        if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
            properties.insert(
                "repositories".to_string(),
                json!({
                    "type": "array",
                    "description": "Optional: your git repositories for the run, each mounted at /workspace/<label> on a work branch of its own. Name each by the id of one of your git repository bindings (aegis.git.list lists them), or by its URL: the binding of that URL and ref you have is used, else one is made with your GitHub credential before the run starts.",
                    "items": {
                        "oneOf": [
                            {
                                "type": "object",
                                "properties": {
                                    "binding_id": {
                                        "type": "string",
                                        "description": "The id of one of your git repository bindings."
                                    },
                                    "branch": {
                                        "type": "string",
                                        "description": "Optional work branch for the run."
                                    }
                                },
                                "required": ["binding_id"],
                                "additionalProperties": false
                            },
                            {
                                "type": "object",
                                "properties": {
                                    "url": {
                                        "type": "string",
                                        "description": "The repository's URL, https:// or git@host:path, with no credential in it."
                                    },
                                    "ref": {
                                        "type": "string",
                                        "description": "Optional branch the run starts from and lands on. Default: the repository's own default branch."
                                    },
                                    "branch": {
                                        "type": "string",
                                        "description": "Optional work branch for the run."
                                    }
                                },
                                "required": ["url"],
                                "additionalProperties": false
                            }
                        ]
                    }
                }),
            );
        }
        schema
    }

    fn schema_aegis_agent_generate() -> Value {
        Self::with_repositories(json!({
            "type": "object",
            "properties": {
                "input": {
                    "type": "string",
                    "description": "Natural-language intent for the agent to create."
                },
                "attachments": {
                    "type": "array",
                    "description": "Files attached to this dispatch. Each entry references a file in a tenant-scoped volume; the agent reads each via aegis.attachment.read({volume_id, path}).",
                    "items": {
                        "type": "object",
                        "required": ["volume_id", "path", "name", "mime_type", "size"],
                        "properties": {
                            "volume_id": { "type": "string" },
                            "path":      { "type": "string" },
                            "name":      { "type": "string" },
                            "mime_type": { "type": "string" },
                            "size":      { "type": "integer" },
                            "sha256":    { "type": "string" }
                        }
                    }
                }
            },
            "required": ["input"]
        }))
    }

    /// JSON schema for the `aegis.agent.logs` builtin tool.
    fn schema_aegis_agent_logs() -> Value {
        json!({
            "type": "object",
            "properties": {
                "agent_id": {
                    "type": "string",
                    "description": "UUID of the agent whose activity log should be retrieved."
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of events to return.",
                    "default": 50
                },
                "offset": {
                    "type": "integer",
                    "description": "Zero-based starting offset into the activity log.",
                    "default": 0
                }
            },
            "required": ["agent_id"]
        })
    }

    /// JSON schema for the `aegis.workflow.list` builtin tool.
    fn schema_aegis_workflow_list() -> Value {
        json!({
            "type": "object",
            "properties": {
                "tenant_id": {
                    "type": "string",
                    "description": "Optional tenant identifier. Defaults to the local tenant."
                },
                "scope": {
                    "type": "string",
                    "enum": ["global", "visible"],
                    "description": "Optional scope filter. 'global' lists only global workflows. 'visible' lists user+tenant+global. Omit to list all for tenant."
                },
                "user_id": {
                    "type": "string",
                    "description": "Optional user ID for 'visible' scope filter."
                },
                "include_ephemeral": {
                    "type": "boolean",
                    "description": "true: also list the versions registered from inline specs, each marked `ephemeral: true`. They are left out otherwise.",
                    "default": false
                }
            }
        })
    }

    /// JSON schema for the `aegis.workflow.validate` builtin tool.
    fn schema_aegis_workflow_validate() -> Value {
        json!({
            "type": "object",
            "properties": {
                "manifest_yaml": {
                    "type": "string",
                    "description": "Full Workflow manifest YAML to parse and deterministically validate."
                }
            },
            "required": ["manifest_yaml"]
        })
    }

    /// JSON schema for the `aegis.workflow.update` builtin tool.
    fn schema_aegis_workflow_update() -> Value {
        json!({
            "type": "object",
            "properties": {
                "manifest_yaml": {
                    "type": "string",
                    "description": "Full Workflow manifest YAML to update an existing workflow."
                },
                "force": {
                    "type": "boolean",
                    "description": "Overwrite an existing version if it already exists."
                }
            },
            "required": ["manifest_yaml"]
        })
    }

    /// JSON schema for the `aegis.workflow.export` builtin tool.
    fn schema_aegis_workflow_export() -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Name of the workflow to export."
                }
            },
            "required": ["name"]
        })
    }

    /// JSON schema for the `aegis.workflow.run` builtin tool.
    fn schema_aegis_workflow_run() -> Value {
        Self::with_repositories(json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Name of the workflow to execute. With `spec`, the inline spec's name: `<tree path>/<pipeline>@<sha256>`."
                },
                "spec": {
                    "type": "string",
                    "description": "Optional: a workflow manifest's text (YAML or JSON), run as the ephemeral version `name` gives, registered once from its exact bytes. Not with `version`."
                },
                "source": {
                    "type": "string",
                    "description": "Optional, with `idempotency_key`: the system the call comes from, 1 to 64 lowercase letters, digits and '-'."
                },
                "idempotency_key": {
                    "type": "string",
                    "description": "Optional, with `source`: 1 to 128 characters. One run is started per (source, key) for 24 hours; a repeat answers that run."
                },
                "intent": {
                    "type": "string",
                    "description": "Natural-language description of the goal for this workflow run. Injected into the workflow input so task activities and agents can access it."
                },
                "input": {
                    "type": "object",
                    "description": "Workflow input parameters."
                },
                "blackboard": {
                    "type": "object",
                    "description": "Optional blackboard overrides merged into the workflow execution before startup."
                },
                "version": {
                    "type": "string",
                    "description": "Optional semantic version of the workflow to execute. When omitted, the latest deployed version is used."
                },
                "edge": {
                    "type": "object",
                    "description": "Optional: the one machine of the workspace, registered for builds, that every container step of the run is run on. The run waits up to 24 hours while the machine is off or busy.",
                    "properties": {
                        "node": {
                            "type": "string",
                            "description": "The machine's node id."
                        }
                    },
                    "required": ["node"],
                    "additionalProperties": false
                },
                "tenant_id": {
                    "type": "string",
                    "description": "Optional tenant identifier. Defaults to the local tenant."
                }
            },
            "required": ["name"]
        }))
    }

    /// JSON schema for the `aegis.workflow.executions.list` builtin tool.
    fn schema_aegis_workflow_executions_list() -> Value {
        json!({
            "type": "object",
            "properties": {
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of results to return, at most 200. When more follow, the answer's `next_offset` is the offset of the next page.",
                    "default": 20
                },
                "offset": {
                    "type": "integer",
                    "description": "Pagination offset.",
                    "default": 0
                },
                "workflow_id": {
                    "type": "string",
                    "description": "Optional workflow UUID or workflow name filter."
                },
                "archived": {
                    "type": "boolean",
                    "description": "True lists the archived executions instead, all of them.",
                    "default": false
                },
                "active": {
                    "type": "boolean",
                    "description": "True lists only the runs that are pending or running.",
                    "default": false
                },
                "tenant_id": {
                    "type": "string",
                    "description": "Optional tenant identifier. Defaults to the local tenant."
                }
            }
        })
    }

    /// JSON schema for the `aegis.workflow.executions.get` builtin tool.
    fn schema_aegis_workflow_executions_get() -> Value {
        json!({
            "type": "object",
            "properties": {
                "execution_id": {
                    "type": "string",
                    "description": "UUID of the workflow execution to inspect."
                },
                "tenant_id": {
                    "type": "string",
                    "description": "Optional tenant identifier. Defaults to the local tenant."
                }
            },
            "required": ["execution_id"]
        })
    }

    /// JSON schema for the `aegis.workflow.status` builtin tool.
    fn schema_aegis_workflow_status() -> Value {
        json!({
            "type": "object",
            "properties": {
                "execution_id": {
                    "type": "string",
                    "description": "UUID of the workflow execution to inspect."
                },
                "view": {
                    "type": "string",
                    "enum": ["steps"],
                    "description": "`steps`: every step of the run with its state, what it does now, its server, image, times and exit code, and the `log` id of each try, which `aegis.workflow.logs` follows. Without the run's input, blackboard and outputs."
                },
                "tenant_id": {
                    "type": "string",
                    "description": "Optional tenant identifier. Defaults to the local tenant."
                }
            },
            "required": ["execution_id"]
        })
    }

    /// JSON schema for the `aegis.workflow.generate` builtin tool.
    fn schema_aegis_workflow_generate() -> Value {
        Self::with_repositories(json!({
            "type": "object",
            "properties": {
                "input": {
                    "type": "string",
                    "description": "Natural-language workflow objective."
                }
            },
            "required": ["input"]
        }))
    }

    /// JSON schema for the `aegis.workflow.wait` builtin tool.
    fn schema_aegis_workflow_wait() -> Value {
        json!({
            "type": "object",
            "properties": {
                "execution_id": {
                    "type": "string",
                    "description": "UUID of the workflow execution to wait for."
                },
                "poll_interval_seconds": {
                    "type": "integer",
                    "description": "Seconds between polls (default: 5)."
                },
                "timeout_seconds": {
                    "type": "integer",
                    "description": "Maximum wait time in seconds (default: 300), at most 300."
                }
            },
            "required": ["execution_id"]
        })
    }

    /// JSON schema for the `aegis.workflow.cancel` builtin tool.
    fn schema_aegis_workflow_cancel() -> Value {
        json!({
            "type": "object",
            "properties": {
                "execution_id": {
                    "type": "string",
                    "description": "UUID of the workflow execution to cancel."
                }
            },
            "required": ["execution_id"]
        })
    }

    /// JSON schema for the `aegis.workflow.signal` builtin tool.
    fn schema_aegis_workflow_signal() -> Value {
        json!({
            "type": "object",
            "properties": {
                "execution_id": {
                    "type": "string",
                    "description": "UUID of the workflow execution to signal."
                },
                "response": {
                    "type": "string",
                    "description": "Human input response text to send to the paused workflow."
                },
                "feedback": {
                    "type": "string",
                    "description": "The person's feedback with the response, read by the workflow as {{human.feedback}}."
                }
            },
            "required": ["execution_id", "response"]
        })
    }

    /// JSON schema for the `aegis.workflow.remove` builtin tool.
    fn schema_aegis_workflow_remove() -> Value {
        json!({
            "type": "object",
            "properties": {
                "execution_id": {
                    "type": "string",
                    "description": "UUID of the workflow execution to remove."
                }
            },
            "required": ["execution_id"]
        })
    }

    /// JSON schema for `aegis.{kind}.archive` and `unarchive` (AEGIS ADR-148
    /// A4): the name, and the version when the name has several.
    fn schema_status_change(kind: &str) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": format!("The {kind}'s name, or its id.")
                },
                "version": {
                    "type": "string",
                    "description": format!("The version to change. Required when the {kind} has several versions.")
                }
            },
            "required": ["name"]
        })
    }

    /// JSON schema for the tools that archive a run and bring it back.
    fn schema_run_archive() -> Value {
        json!({
            "type": "object",
            "properties": {
                "execution_id": {
                    "type": "string",
                    "description": "UUID of the execution."
                },
                "tenant_id": {
                    "type": "string",
                    "description": "Optional tenant identifier. Defaults to the local tenant."
                }
            },
            "required": ["execution_id"]
        })
    }

    /// JSON schema for `aegis.{kind}.versions`.
    fn schema_versions(kind: &str) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": format!("The {kind}'s name.")
                }
            },
            "required": ["name"]
        })
    }

    /// JSON schema for `aegis.agent.promote` and `aegis.agent.demote`.
    fn schema_scope_change(kind: &str, verb: &str, default_scope: &str) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": format!("The {kind}'s name or ID to {verb}.")
                },
                "target_scope": {
                    "type": "string",
                    "enum": ["tenant", "global"],
                    "description": format!("Target scope (default: {default_scope}).")
                },
                "tenant_id": {
                    "type": "string",
                    "description": "Optional tenant identifier. Defaults to the local tenant."
                }
            },
            "required": ["name"]
        })
    }

    /// JSON schema for the `aegis.workflow.promote` builtin tool.
    fn schema_aegis_workflow_promote() -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Workflow name or ID to promote."
                },
                "target_scope": {
                    "type": "string",
                    "enum": ["tenant", "global"],
                    "description": "Target scope (default: global)."
                },
                "tenant_id": {
                    "type": "string",
                    "description": "Optional tenant identifier. Defaults to the local tenant."
                }
            },
            "required": ["name"]
        })
    }

    /// JSON schema for the `aegis.workflow.demote` builtin tool.
    fn schema_aegis_workflow_demote() -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Workflow name or ID to demote."
                },
                "target_scope": {
                    "type": "string",
                    "enum": ["tenant", "global"],
                    "description": "Target scope (default: tenant)."
                },
                "tenant_id": {
                    "type": "string",
                    "description": "Optional tenant identifier. Defaults to the local tenant."
                }
            },
            "required": ["name"]
        })
    }

    /// JSON schema for the `aegis.execute.intent` builtin tool.
    fn schema_aegis_execute_intent() -> Value {
        Self::with_repositories(json!({
            "type": "object",
            "properties": {
                "intent": {
                    "type": "string",
                    "description": "Natural-language description of what to execute (e.g. 'resize images in /workspace to 800x600')."
                },
                "inputs": {
                    "type": "object",
                    "description": "Optional structured inputs passed to the pipeline."
                },
                "volume_id": {
                    "type": "string",
                    "description": "Optional persistent volume ID to use as workspace. When omitted, an ephemeral volume is created."
                },
                "language": {
                    "type": "string",
                    "enum": ["python", "javascript", "bash"],
                    "description": "Execution language (default: python)."
                },
                "timeout_seconds": {
                    "type": "integer",
                    "description": "Optional execution timeout in seconds."
                },
                "tenant_id": {
                    "type": "string",
                    "description": "Optional tenant identifier. Defaults to the local tenant."
                },
                "attachments": {
                    "type": "array",
                    "description": "Files attached to this dispatch. Each entry references a file in a tenant-scoped volume; the agent reads each via aegis.attachment.read({volume_id, path}).",
                    "items": {
                        "type": "object",
                        "required": ["volume_id", "path", "name", "mime_type", "size"],
                        "properties": {
                            "volume_id": { "type": "string" },
                            "path":      { "type": "string" },
                            "name":      { "type": "string" },
                            "mime_type": { "type": "string" },
                            "size":      { "type": "integer" },
                            "sha256":    { "type": "string" }
                        }
                    }
                }
            },
            "required": ["intent"]
        }))
    }

    /// JSON schema for the `aegis.execute.status` builtin tool.
    fn schema_aegis_execute_status() -> Value {
        json!({
            "type": "object",
            "properties": {
                "pipeline_execution_id": {
                    "type": "string",
                    "description": "UUID of the pipeline execution to check."
                },
                "tenant_id": {
                    "type": "string",
                    "description": "Optional tenant identifier. Defaults to the local tenant."
                }
            },
            "required": ["pipeline_execution_id"]
        })
    }

    /// JSON schema for the `aegis.execute.wait` builtin tool.
    fn schema_aegis_execute_wait() -> Value {
        json!({
            "type": "object",
            "properties": {
                "execution_id": {
                    "type": "string",
                    "description": "UUID of the workflow/pipeline execution to wait for."
                },
                "poll_interval_seconds": {
                    "type": "integer",
                    "description": "Seconds between polls (default: 5)."
                },
                "timeout_seconds": {
                    "type": "integer",
                    "description": "Maximum wait time in seconds (default: 300), at most 300."
                }
            },
            "required": ["execution_id"]
        })
    }

    /// JSON schema for the `aegis.task.execute` builtin tool.
    fn schema_aegis_task_execute() -> Value {
        Self::with_repositories(json!({
            "type": "object",
            "properties": {
                "agent_id": {
                    "type": "string",
                    "description": "UUID or Name of the agent to execute."
                },
                "intent": {
                    "type": "string",
                    "description": "Free-form natural-language steering for the agent. Use when the agent has no input_schema. When input_schema is present, intent is optional supplemental context."
                },
                "input": {
                    "type": "object",
                    "description": "Structured data for the agent. When the agent declares input_schema, pass exactly the properties defined there — do not wrap them in additional keys. When the agent has no input_schema, omit this field and use 'intent' instead."
                },
                "version": {
                    "type": "string",
                    "description": "Optional semantic version of the agent to execute. When omitted, the latest deployed version is used."
                },
                "attachments": {
                    "type": "array",
                    "description": "Files attached to this dispatch. Each entry references a file in a tenant-scoped volume; the agent reads each via aegis.attachment.read({volume_id, path}).",
                    "items": {
                        "type": "object",
                        "required": ["volume_id", "path", "name", "mime_type", "size"],
                        "properties": {
                            "volume_id": { "type": "string" },
                            "path":      { "type": "string" },
                            "name":      { "type": "string" },
                            "mime_type": { "type": "string" },
                            "size":      { "type": "integer" },
                            "sha256":    { "type": "string" }
                        }
                    }
                }
            },
            "required": ["agent_id"]
        }))
    }

    /// JSON schema for `aegis.schedule.create` (`create`) and
    /// `aegis.schedule.update` (AEGIS ADR-139 N11). `contexts` and
    /// `repositories` are reserved dispatch keys the client writes from the
    /// person's choices, never offered here.
    fn schema_aegis_schedule_write(create: bool) -> Value {
        let mut properties = json!({
            "name": {
                "type": "string",
                "description": "Your label for the schedule, 1 to 80 characters."
            },
            "target_kind": {
                "type": "string",
                "enum": ["agent", "workflow"],
                "description": "Whether the schedule starts an agent or a workflow."
            },
            "target": {
                "type": "string",
                "description": "UUID or name of the agent, or name of the workflow, each run starts."
            },
            "version": {
                "type": "string",
                "description": "Optional version of the agent or workflow, by name only. When omitted, each run uses the latest."
            },
            "intent": {
                "type": "string",
                "description": "Free-form natural-language steering each run is given, as aegis.task.execute and aegis.workflow.run take it."
            },
            "input": {
                "type": "object",
                "description": "Structured input each run is given. When the agent or workflow declares input_schema, pass exactly the properties defined there."
            },
            "attachments": {
                "type": "array",
                "description": "Files each run is given. Each entry references a file in a tenant-scoped volume.",
                "items": {
                    "type": "object",
                    "required": ["volume_id", "path", "name", "mime_type", "size"],
                    "properties": {
                        "volume_id": { "type": "string" },
                        "path":      { "type": "string" },
                        "name":      { "type": "string" },
                        "mime_type": { "type": "string" },
                        "size":      { "type": "integer" },
                        "sha256":    { "type": "string" }
                    }
                }
            },
            "at": {
                "type": "string",
                "description": "For one run: an RFC 3339 time at least one minute from now and at most a year ahead. Give either at or recurrence."
            },
            "recurrence": {
                "type": "object",
                "description": "For a run again and again. Give either at or recurrence.",
                "properties": {
                    "cron": {
                        "type": "string",
                        "description": "Five fields: minute, hour, day of month, month and day of week, such as \"0 15 * * 1-5\"."
                    },
                    "timezone": {
                        "type": "string",
                        "description": "A time zone name such as Europe/Berlin. Default: UTC."
                    },
                    "jitter_seconds": {
                        "type": "integer",
                        "description": "Up to this many seconds of random delay before each run. Default: 0."
                    }
                },
                "required": ["cron"]
            }
        });
        let required = if create {
            json!(["name", "target_kind", "target"])
        } else {
            properties["schedule_id"] = json!({
                "type": "string",
                "description": "The id of the schedule to update."
            });
            json!(["schedule_id"])
        };
        json!({
            "type": "object",
            "properties": properties,
            "required": required
        })
    }

    /// JSON schema for the `aegis.schedule.*` tools that name one schedule.
    fn schema_aegis_schedule_by_id() -> Value {
        json!({
            "type": "object",
            "properties": {
                "schedule_id": {
                    "type": "string",
                    "description": "The id of the schedule."
                }
            },
            "required": ["schedule_id"]
        })
    }

    /// JSON schema for `aegis.schedule.runs`.
    fn schema_aegis_schedule_runs() -> Value {
        json!({
            "type": "object",
            "properties": {
                "schedule_id": {
                    "type": "string",
                    "description": "The id of the schedule."
                },
                "limit": {
                    "type": "integer",
                    "description": "The most runs answered, 1 to 100. Default: 20."
                }
            },
            "required": ["schedule_id"]
        })
    }

    /// JSON schema for the `aegis.approval.status` builtin tool (ADR-126 D4).
    fn schema_aegis_approval_status() -> Value {
        json!({
            "type": "object",
            "properties": {
                "approval_id": {
                    "type": "string",
                    "description": "The approval_id an approval_pending result returned."
                }
            },
            "required": ["approval_id"]
        })
    }

    /// JSON schema for the `aegis.goal.create` builtin tool (ADR-131 D2, U8).
    fn schema_aegis_goal_create() -> Value {
        json!({
            "type": "object",
            "properties": {
                "statement": {
                    "type": "string",
                    "description": "The user's request, verbatim; at most 32,768 characters."
                },
                "client_ref": {
                    "type": "string",
                    "description": "The caller's opaque reference, for Zaru Web the conversation id. An open goal under the same reference is closed superseded."
                },
                "channel": {
                    "type": "string",
                    "enum": ["web", "api"]
                }
            },
            "required": ["statement", "client_ref", "channel"]
        })
    }

    /// JSON schema for the `aegis.goal.evaluate` builtin tool (ADR-131 D2,
    /// U2, U8).
    fn schema_aegis_goal_evaluate() -> Value {
        json!({
            "type": "object",
            "properties": {
                "goal_id": { "type": "string" },
                "companion_answer": {
                    "type": "string",
                    "description": "The text the companion showed the user in the turn just ended; read to 8,192 characters."
                },
                "round": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "The round asked about: absent on a goal's first evaluation, then the round the last answer carried."
                }
            },
            "required": ["goal_id", "companion_answer"]
        })
    }

    /// JSON schema for the `aegis.goal.status` builtin tool (ADR-131 D2, U8).
    fn schema_aegis_goal_status() -> Value {
        json!({
            "type": "object",
            "properties": {
                "goal_id": { "type": "string" }
            },
            "required": ["goal_id"]
        })
    }

    /// JSON schema for the `aegis.goal.cancel` builtin tool (ADR-131 U33).
    fn schema_aegis_goal_cancel() -> Value {
        json!({
            "type": "object",
            "properties": {
                "goal_id": { "type": "string" },
                "reason": {
                    "type": "string",
                    "description": "Why the person stopped the goal, in their words; kept with the goal, to 1,000 characters."
                }
            },
            "required": ["goal_id"]
        })
    }

    /// JSON schema for the `aegis.document.render` builtin tool (ADR-135 D6):
    /// the document's text and its format; a title and a file name optional.
    fn schema_aegis_document_render() -> Value {
        json!({
            "type": "object",
            "properties": {
                "content": {
                    "type": "string",
                    "description": "The document's text, in Markdown or plain text."
                },
                "format": {
                    "type": "string",
                    "enum": ["pdf", "docx", "html", "md"],
                    "description": "The file format to render: pdf, docx, html or md."
                },
                "title": {
                    "type": "string",
                    "description": "The document's title, shown at its head; it names the file when no filename is given."
                },
                "filename": {
                    "type": "string",
                    "description": "The file's name, without a directory; the format's extension is added."
                }
            },
            "required": ["content", "format"]
        })
    }

    /// JSON schema for the `aegis.task.status` builtin tool.
    fn schema_aegis_task_status() -> Value {
        json!({
            "type": "object",
            "properties": {
                "execution_id": {
                    "type": "string",
                    "description": "UUID of the execution to check."
                }
            },
            "required": ["execution_id"]
        })
    }

    /// JSON schema for the `aegis.task.wait` builtin tool.
    fn schema_aegis_task_wait() -> Value {
        json!({
            "type": "object",
            "properties": {
                "execution_id": {
                    "type": "string",
                    "description": "UUID of the execution to wait for."
                },
                "poll_interval_seconds": {
                    "type": "integer",
                    "description": "Seconds between status polls (default 10).",
                    "minimum": 1
                },
                "timeout_seconds": {
                    "type": "integer",
                    "description": "Maximum seconds to wait before returning a timeout (default 600), at most 600.",
                    "minimum": 1
                }
            },
            "required": ["execution_id"]
        })
    }

    /// JSON schema for the `aegis.agent.wait` builtin tool.
    fn schema_aegis_agent_wait() -> Value {
        json!({
            "type": "object",
            "properties": {
                "execution_id": {
                    "type": "string",
                    "description": "UUID of the execution to wait for."
                },
                "poll_interval_seconds": {
                    "type": "integer",
                    "description": "Seconds between status polls (default 10).",
                    "minimum": 1
                },
                "timeout_seconds": {
                    "type": "integer",
                    "description": "Maximum seconds to wait before returning a timeout (default 600), at most 600.",
                    "minimum": 1
                }
            },
            "required": ["execution_id"]
        })
    }

    /// JSON schema for the `aegis.workflow.logs` builtin tool.
    fn schema_aegis_workflow_logs() -> Value {
        json!({
            "type": "object",
            "properties": {
                "execution_id": {
                    "type": "string",
                    "description": "the id `aegis.workflow.run` answered"
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of events to return, in sequence order.",
                    "default": 50,
                    "minimum": 0,
                    "maximum": 200
                },
                "offset": {
                    "type": "integer",
                    "description": "Number of events to skip from the run's first event.",
                    "default": 0,
                    "minimum": 0
                },
                "log": {
                    "type": "string",
                    "description": "The `log` of one try of a step, from `aegis.workflow.status` with `view: \"steps\"`. Answers what that step printed, also while it runs, instead of the run's events. To follow it, ask again with `from` set to the answer's `next` until `ended` is true."
                },
                "from": {
                    "type": "integer",
                    "description": "With `log`: the position to read from, 0 or an answer's `next`.",
                    "minimum": 0
                },
                "tail_bytes": {
                    "type": "integer",
                    "description": "With `log` and without `from`: read only the last bytes.",
                    "minimum": 0
                },
                "max_bytes": {
                    "type": "integer",
                    "description": "With `log`: the most output in one answer.",
                    "default": 262144,
                    "minimum": 1,
                    "maximum": 1048576
                },
                "wait_seconds": {
                    "type": "integer",
                    "description": "With `log`: how long to wait for more output when there is none.",
                    "default": 0,
                    "minimum": 0,
                    "maximum": 20
                },
                "tenant_id": {
                    "type": "string",
                    "description": "Optional tenant identifier. Defaults to the local tenant."
                }
            },
            "required": ["execution_id"]
        })
    }

    /// JSON schema for the `aegis.task.logs` builtin tool.
    fn schema_aegis_task_logs() -> Value {
        json!({
            "type": "object",
            "properties": {
                "execution_id": {
                    "type": "string",
                    "description": "UUID of the execution whose event log should be retrieved."
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of events to return.",
                    "default": 50
                },
                "offset": {
                    "type": "integer",
                    "description": "Zero-based starting offset into the persisted event log.",
                    "default": 0
                }
            },
            "required": ["execution_id"]
        })
    }

    /// JSON schema for the `aegis.task.list` builtin tool.
    fn schema_aegis_task_list() -> Value {
        json!({
            "type": "object",
            "properties": {
                "agent_id": {
                    "type": "string",
                    "description": "Optional UUID to filter by agent."
                },
                "archived": {
                    "type": "boolean",
                    "description": "True lists the archived executions instead, all of them.",
                    "default": false
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of results, at most 200. When more follow, the answer's `next_offset` is the offset of the next page.",
                    "default": 20
                },
                "offset": {
                    "type": "integer",
                    "description": "Results to skip, newest first: the `next_offset` of the page before.",
                    "default": 0
                }
            }
        })
    }

    /// JSON schema for the `aegis.task.cancel` builtin tool.
    fn schema_aegis_task_cancel() -> Value {
        json!({
            "type": "object",
            "properties": {
                "execution_id": {
                    "type": "string",
                    "description": "UUID of the execution to cancel."
                }
            },
            "required": ["execution_id"]
        })
    }

    /// JSON schema for the `aegis.task.remove` builtin tool.
    fn schema_aegis_task_remove() -> Value {
        json!({
            "type": "object",
            "properties": {
                "execution_id": {
                    "type": "string",
                    "description": "UUID of the execution to remove."
                }
            },
            "required": ["execution_id"]
        })
    }

    /// JSON schema for the `aegis.system.info` builtin tool.
    fn schema_aegis_system_info() -> Value {
        json!({
            "type": "object",
            "properties": {}
        })
    }

    /// JSON schema for the `aegis.system.config` builtin tool.
    fn schema_aegis_system_config() -> Value {
        json!({
            "type": "object",
            "properties": {}
        })
    }

    /// JSON schema for the `aegis.edge.fleet.list` builtin tool.
    fn schema_aegis_edge_fleet_list() -> Value {
        json!({
            "type": "object",
            "properties": {
                "target": {
                    "description": "EdgeTarget: { Node: '...' } | { Group: '...' } | { Selector: { os, arch, tools, labels, tags } } | 'All'."
                }
            },
            "required": ["target"]
        })
    }

    /// JSON schema for the `aegis.edge.fleet.invoke` builtin tool.
    /// A daemon release: an https URL and the SHA-256 of what it serves.
    fn schema_daemon_release() -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": { "type": "string", "description": "An https URL serving the aegis executable." },
                "sha256": { "type": "string", "description": "Its SHA-256, 64 hex digits; checked on the hub and again on the host." }
            },
            "required": ["url", "sha256"]
        })
    }

    fn schema_aegis_edge_spoke_register() -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "A name unique among your spokes." },
                "hub": { "type": "string", "description": "The node id of the hub edge that reaches it; one of your edges declaring ssh-hub." },
                "address": { "type": "string", "description": "Its address, as the hub reaches it." },
                "port": { "type": "integer", "description": "Its SSH port. Default 22." },
                "user": { "type": "string", "description": "The SSH user." },
                "host_key": { "type": "string", "description": "Its pinned SSH host key, as an authorized_keys line (ssh-ed25519 AAAA...). A host presenting any other key is refused." },
                "ssh_key": { "type": "string", "description": "path#field of its SSH private key in your host-state secrets; never the key itself." },
                "tags": { "type": "array", "items": { "type": "string" }, "description": "Tags a target selector matches." },
                "labels": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Labels a target selector matches." },
                "daemon": { "type": "string", "description": "The node id of the edge daemon this host runs, when it runs one; never its hub." }
            },
            "required": ["name", "hub", "address", "user", "host_key", "ssh_key"]
        })
    }

    fn schema_aegis_edge_fleet_invoke() -> Value {
        json!({
            "type": "object",
            "properties": {
                "target": { "description": "EdgeTarget — see aegis.edge.fleet.list." },
                "tool_name": { "type": "string", "description": "Name of the tool to dispatch on every resolved edge daemon." },
                "args": { "type": "object", "description": "JSON object of tool arguments." },
                "mode": { "type": "string", "enum": ["sequential", "parallel", "rolling"], "description": "How the hosts are reached. Default sequential." },
                "batch": { "type": "integer", "minimum": 1, "description": "Hosts per batch when mode is rolling. Default 1." },
                "max_concurrency": { "type": "integer", "minimum": 1, "description": "At most this many hosts at once." },
                "failure_policy": { "type": "string", "enum": ["fail-fast", "continue", "stop-after"], "description": "What a failed host does to the run. Default fail-fast." },
                "stop_after": { "type": "integer", "minimum": 1, "description": "Failures that stop the run when failure_policy is stop-after. Default 1." },
                "require_min_targets": { "type": "integer", "minimum": 1, "description": "The run is cancelled, reaching no host, when fewer hosts resolve." },
                "deadline_secs": { "type": "integer", "minimum": 1, "maximum": crate::domain::edge_fleet::MAX_FLEET_DEADLINE_SECS, "description": "Each host's deadline in seconds, at most a day (86400). Default 60." },
                "fleet_command_id": { "type": "string", "format": "uuid", "description": "The run's id, named by the caller so it can cancel the run while this call waits. Refused when a run with that id is in flight. Default: a new id." }
            },
            "required": ["target", "tool_name"]
        })
    }

    /// JSON schema for the `aegis.edge.fleet.cancel` builtin tool.
    fn schema_aegis_edge_fleet_cancel() -> Value {
        json!({
            "type": "object",
            "properties": {
                "fleet_command_id": { "type": "string", "description": "UUID returned by aegis.edge.fleet.invoke." }
            },
            "required": ["fleet_command_id"]
        })
    }

    /// JSON schema for the `aegis.agent.search` builtin tool.
    fn schema_aegis_agent_search() -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Natural-language description of the agent you are looking for."
                },
                "tenant_id": {
                    "type": "string",
                    "description": "Tenant ID to search within. Defaults to current tenant."
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum results (1-100, tier-dependent cap). Default: 10."
                },
                "min_score": {
                    "type": "number",
                    "description": "Minimum relevance score threshold (0.0-1.0). Default: 0.3."
                },
                "labels": {
                    "type": "object",
                    "description": "Label key-value pairs to filter by. All must match.",
                    "additionalProperties": { "type": "string" }
                },
                "status": {
                    "type": "string",
                    "description": "Filter by agent status.",
                    "enum": ["active", "paused", "failed"]
                },
                "include_platform_templates": {
                    "type": "boolean",
                    "description": "Include platform-provided template agents. Default: true."
                }
            },
            "required": ["query"]
        })
    }

    /// JSON schema for the `aegis.workflow.search` builtin tool.
    fn schema_aegis_workflow_search() -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Natural-language description of the workflow you are looking for."
                },
                "tenant_id": {
                    "type": "string",
                    "description": "Tenant ID to search within. Defaults to current tenant."
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum results (1-100, tier-dependent cap). Default: 10."
                },
                "min_score": {
                    "type": "number",
                    "description": "Minimum relevance score threshold (0.0-1.0). Default: 0.3."
                },
                "labels": {
                    "type": "object",
                    "description": "Label key-value pairs to filter by. All must match.",
                    "additionalProperties": { "type": "string" }
                },
                "include_platform_templates": {
                    "type": "boolean",
                    "description": "Include platform-provided template workflows. Default: true."
                }
            },
            "required": ["query"]
        })
    }

    /// JSON schema for the `aegis.workflow.create` builtin tool.
    fn schema_aegis_workflow_create() -> Value {
        json!({
            "type": "object",
            "properties": {
                "manifest_yaml": {
                    "type": "string",
                    "description": "Full Workflow manifest YAML to parse, validate, semantically judge, and register."
                },
                "force": {
                    "type": "boolean",
                    "description": "Overwrite an existing version if it already exists."
                },
                "task_context": {
                    "type": "string",
                    "description": "Optional task context to guide semantic judges."
                },
                "judge_agents": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Judge agents to use for semantic validation, each by its name or its agent id, among the agents your workspace sees."
                },
                "min_score": {
                    "type": "number",
                    "description": "Minimum consensus score required for deployment."
                },
                "min_confidence": {
                    "type": "number",
                    "description": "Minimum consensus confidence required for deployment."
                }
            },
            "required": ["manifest_yaml"]
        })
    }

    /// JSON schema for the `aegis.runtime.list` builtin tool.
    fn schema_aegis_runtime_list() -> Value {
        json!({
            "type": "object",
            "properties": {
                "language": {
                    "type": "string",
                    "description": "Optional: filter by language name (e.g. \"python\", \"go\")"
                }
            }
        })
    }

    /// JSON schema for the `aegis.execution.file` builtin tool.
    fn schema_aegis_execution_file() -> Value {
        json!({
            "type": "object",
            "properties": {
                "execution_id": {
                    "type": "string",
                    "description": "The execution ID. Required unless volume_id is given."
                },
                "volume_id": {
                    "type": "string",
                    "description": "Read the file from this volume of yours instead of the execution's workspace: the volume_id an aegis.image.generate answer names for each file."
                },
                "path": {
                    "type": "string",
                    "description": "File path (e.g. 'output.md' or '/workspace/output.md'); with volume_id, the path inside that volume (e.g. 'generated/<batch>/1.jpg')."
                }
            },
            "required": ["path"]
        })
    }

    /// JSON schema for the `aegis.attachment.read` builtin tool.
    fn schema_aegis_attachment_read() -> Value {
        json!({
            "type": "object",
            "properties": {
                "volume_id": {
                    "type": "string",
                    "description": "UUID of the tenant-scoped volume containing the attachment."
                },
                "path": {
                    "type": "string",
                    "description": "POSIX path of the attachment within the volume."
                }
            },
            "required": ["volume_id", "path"]
        })
    }

    /// Returns `true` if the operator has flagged `tool_name` to bypass the inner-loop
    /// semantic judge in a builtin dispatcher's capability entry.
    ///
    /// Called by `ToolInvocationService::invoke_tool_internal` before running the
    /// `spec.execution.tool_validation` pipeline (see ADR-049 and NODE_CONFIGURATION_SPEC_V1.md).
    pub async fn is_skip_judge(&self, tool_name: &str) -> bool {
        for dispatcher in &self.builtin_dispatchers {
            for cap in &dispatcher.capabilities {
                if cap.name == tool_name && cap.skip_judge {
                    return true;
                }
            }
        }

        false
    }

    /// Whether a call of `tool_name` waits for its user at the approval gate
    /// (AEGIS ADR-126 D1): the tool catalogue's entry is marked, or a
    /// capability entry of the node configuration (a builtin dispatcher's, or
    /// a `spec.tool_capabilities` entry whose pattern matches) carries
    /// `requires_approval: true`. Any mark gates; none can clear another.
    /// Whether `tool_name` is a built-in tool marked read-only on its
    /// definition (P1).
    pub fn builtin_is_read_only(tool_name: &str) -> bool {
        BuiltinToolDefinition::lookup(tool_name).is_some_and(|d| d.read_only)
    }

    /// Whether `tool_name` is a built-in tool marked operator-only on its
    /// definition: the operator gate refuses it to every caller who is not
    /// an operator, and a refusal of it is never one click.
    pub fn builtin_is_operator_only(tool_name: &str) -> bool {
        BuiltinToolDefinition::lookup(tool_name).is_some_and(|d| d.operator_only)
    }

    /// The per-tool operator gate at dispatch (AEGIS security-audits/014
    /// §5, fix B): whether a call of `tool_name` by the caller `scope`
    /// names, in the security context `context_name`, may run.
    ///
    /// A tool not marked operator-only is always admitted here; the
    /// context's allow-list and the profile decide it as before. A tool
    /// marked operator-only is admitted only in [`OPERATOR_CONTEXT`], and
    /// only for an operator: an `Operator` identity, or a dispatch under an
    /// active operator escalation (AEGIS ADR-129 D14, D19), which is how an
    /// escalated consumer's call reaches dispatch. A consumer user, a tenant
    /// user and a service account are refused, whatever context they are in.
    pub fn operator_gate_admits(
        scope: &crate::domain::iam::tenant_scope::TenantScope,
        context_name: &str,
        tool_name: &str,
    ) -> bool {
        use crate::domain::iam::IdentityKind;
        if !Self::builtin_is_operator_only(tool_name) {
            return true;
        }
        context_name == OPERATOR_CONTEXT
            && (matches!(scope.identity_kind, IdentityKind::Operator { .. })
                || scope.is_escalated())
    }

    pub fn requires_approval(&self, tool_name: &str) -> bool {
        if BuiltinToolDefinition::lookup(tool_name).is_some_and(|d| d.requires_approval) {
            return true;
        }
        if self
            .builtin_dispatchers
            .iter()
            .flat_map(|d| d.capabilities.iter())
            .any(|cap| cap.name == tool_name && cap.requires_approval)
        {
            return true;
        }
        self.tool_capabilities
            .iter()
            .any(|entry| entry.requires_approval && entry.matches(tool_name))
    }

    /// What `tool_name` declares to the approval gate (AEGIS ADR-126, Update
    /// of 2026-10-04, clause 1): its input contract's declaration where it
    /// makes one, otherwise its builtin dispatcher's capability entry,
    /// otherwise the first `spec.tool_capabilities` entry, in the order the
    /// configuration lists them, whose pattern matches; otherwise nothing,
    /// and the gate's fallback applies.
    pub fn approval_contract(&self, tool_name: &str) -> ApprovalContract {
        let declared = crate::domain::mcp::ToolInputContract::approval_contract(tool_name);
        if !declared.is_empty() {
            return declared;
        }
        if let Some(cap) = self
            .builtin_dispatchers
            .iter()
            .flat_map(|d| d.capabilities.iter())
            .find(|cap| cap.name == tool_name)
        {
            return cap.approval_contract();
        }
        self.tool_capabilities
            .iter()
            .find(|entry| entry.matches(tool_name))
            .map(|entry| entry.approval_contract())
            .unwrap_or_default()
    }

    /// AEGIS ADR-151 P1: whether every `version_argument` a builtin
    /// dispatcher's capability entry declares names an argument of its
    /// tool's input schema; the refusal names the first tool and argument
    /// that do not. Checked when the node configuration loads. A tool whose
    /// schema the orchestrator does not hold (a remote tool a
    /// `spec.tool_capabilities` entry speaks for) is not checked here: its
    /// call stores a precondition only when it carries the argument.
    pub fn check_version_arguments(&self) -> Result<(), String> {
        for cap in self
            .builtin_dispatchers
            .iter()
            .flat_map(|d| d.capabilities.iter())
        {
            let Some(argument) = cap.version_argument.as_deref() else {
                continue;
            };
            let schema = Self::schema_for_builtin(&cap.name);
            let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
                continue;
            };
            if !properties.contains_key(argument) {
                return Err(format!(
                    "version_argument of tool '{}' names '{argument}', which is not an argument of its input schema",
                    cap.name
                ));
            }
        }
        Ok(())
    }
}

/// Which outbound mail tool a schema is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutboundShape {
    Draft,
    Send,
    Reply,
}

/// Which calendar tool a schema is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CalendarShape {
    Calendars,
    List,
    Read,
    Create,
    Update,
    Delete,
    Respond,
}

// =============================================================================
// ToolMetadata — Tool discovery metadata
// =============================================================================

/// Tool metadata exposed to LLM prompts for tool discovery and schema injection.
///
/// Fields are serialized as camelCase to match the MCP protocol specification
/// (e.g., `input_schema` → `inputSchema`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolMetadata {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    /// ADR-117: when set to `"edge"` the dispatcher routes this tool through
    /// the EdgeRouter instead of the local builtin / MCP / SEAL chain. Default
    /// `None` keeps every existing tool on its current path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor: Option<String>,
    /// ADR-117: when `true` the tool is eligible for fleet (multi-target) fan
    /// out via `aegis.edge.fleet.invoke`. Default `false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fleet_capable: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::node_config::{BuiltinDispatcherConfig, CapabilityConfig};

    #[tokio::test]
    async fn test_list_tools_includes_aegis_authoring_tool_schemas() {
        let builtins = vec![
            BuiltinDispatcherConfig {
                name: "aegis.agent.create".to_string(),
                description: "Create and deploy agent manifests".to_string(),
                enabled: true,
                capabilities: vec![CapabilityConfig {
                    name: "aegis.agent.create".to_string(),
                    skip_judge: true,
                    requires_approval: false,
                    binding_argument: None,
                    version_argument: None,
                    approval_summary: None,
                }],
                api_key: None,
            },
            BuiltinDispatcherConfig {
                name: "aegis.workflow.create".to_string(),
                description: "Create, validate, and register workflows".to_string(),
                enabled: true,
                capabilities: vec![CapabilityConfig {
                    name: "aegis.workflow.create".to_string(),
                    skip_judge: true,
                    requires_approval: false,
                    binding_argument: None,
                    version_argument: None,
                    approval_summary: None,
                }],
                api_key: None,
            },
            BuiltinDispatcherConfig {
                name: "aegis.task.logs".to_string(),
                description: "Inspect persisted task execution events".to_string(),
                enabled: true,
                capabilities: vec![CapabilityConfig {
                    name: "aegis.task.logs".to_string(),
                    skip_judge: true,
                    requires_approval: false,
                    binding_argument: None,
                    version_argument: None,
                    approval_summary: None,
                }],
                api_key: None,
            },
            BuiltinDispatcherConfig {
                name: "aegis.workflow.status".to_string(),
                description: "Inspect workflow execution state".to_string(),
                enabled: true,
                capabilities: vec![CapabilityConfig {
                    name: "aegis.workflow.status".to_string(),
                    skip_judge: true,
                    requires_approval: false,
                    binding_argument: None,
                    version_argument: None,
                    approval_summary: None,
                }],
                api_key: None,
            },
        ];

        let router = ToolRouter::new(builtins);
        let tools = router.list_tools().await.unwrap();

        let agent_tool = tools.iter().find(|t| t.name == "aegis.agent.create");
        assert!(agent_tool.is_some(), "expected aegis.agent.create tool");
        let agent_schema = &agent_tool.unwrap().input_schema;
        assert_eq!(
            agent_schema["required"][0].as_str(),
            Some("manifest_yaml"),
            "manifest_yaml must be required for aegis.agent.create"
        );

        let workflow_tool = tools.iter().find(|t| t.name == "aegis.workflow.create");
        assert!(
            workflow_tool.is_some(),
            "expected aegis.workflow.create tool"
        );
        let workflow_schema = &workflow_tool.unwrap().input_schema;
        assert_eq!(
            workflow_schema["required"][0].as_str(),
            Some("manifest_yaml"),
            "manifest_yaml must be required for aegis.workflow.create"
        );
        assert!(
            workflow_schema["properties"]["judge_agents"].is_object(),
            "judge_agents property should be present in workflow schema"
        );

        let task_logs_tool = tools.iter().find(|t| t.name == "aegis.task.logs");
        assert!(task_logs_tool.is_some(), "expected aegis.task.logs tool");
        let task_logs_schema = &task_logs_tool.unwrap().input_schema;
        assert_eq!(
            task_logs_schema["required"][0].as_str(),
            Some("execution_id"),
            "execution_id must be required for aegis.task.logs"
        );
        assert_eq!(
            task_logs_schema["properties"]["limit"]["default"],
            json!(50)
        );
        assert_eq!(
            task_logs_schema["properties"]["offset"]["default"],
            json!(0)
        );

        let workflow_status_tool = tools.iter().find(|t| t.name == "aegis.workflow.status");
        assert!(
            workflow_status_tool.is_some(),
            "expected aegis.workflow.status tool"
        );
        let workflow_status_schema = &workflow_status_tool.unwrap().input_schema;
        assert_eq!(
            workflow_status_schema["required"][0].as_str(),
            Some("execution_id"),
            "execution_id must be required for aegis.workflow.status"
        );
    }

    /// `aegis.workflow.logs` names the run it reads, `execution_id`, as
    /// required, and its paging arguments as integers with their defaults,
    /// so a caller sends them and the tool honours them.
    #[tokio::test]
    async fn workflow_logs_schema_requires_execution_id_and_declares_its_paging() {
        let tools = ToolRouter::new(vec![]).list_tools().await.unwrap();
        let schema = &tools
            .iter()
            .find(|tool| tool.name == "aegis.workflow.logs")
            .expect("aegis.workflow.logs is advertised")
            .input_schema;
        println!("aegis.workflow.logs input schema: {schema}");
        assert_eq!(
            schema["required"],
            json!(["execution_id"]),
            "execution_id must be required for aegis.workflow.logs"
        );
        assert_eq!(schema["properties"]["execution_id"]["type"], "string");
        assert_eq!(
            schema["properties"]["execution_id"]["description"],
            "the id `aegis.workflow.run` answered"
        );
        assert_eq!(schema["properties"]["limit"]["type"], "integer");
        assert_eq!(schema["properties"]["limit"]["default"], json!(50));
        assert_eq!(schema["properties"]["limit"]["maximum"], json!(200));
        assert_eq!(schema["properties"]["offset"]["type"], "integer");
        assert_eq!(schema["properties"]["offset"]["default"], json!(0));
    }

    /// A run that ended leaves the lists by being archived, and comes back.
    #[tokio::test]
    async fn the_tools_that_archive_a_run_are_listed() {
        let router = ToolRouter::new(ToolRouter::builtin_dispatchers());
        let tools = router.list_tools().await.unwrap();
        for name in [
            "aegis.task.archive",
            "aegis.task.unarchive",
            "aegis.workflow.executions.archive",
            "aegis.workflow.executions.unarchive",
        ] {
            assert!(tools.iter().any(|tool| tool.name == name), "{name}");
            assert!(!ToolRouter::builtin_is_read_only(name), "{name}");
        }
    }

    #[tokio::test]
    async fn test_list_tools_advertises_implemented_workflow_builtins() {
        let builtins = vec![
            BuiltinDispatcherConfig {
                name: "aegis.workflow.cancel".to_string(),
                description: "Cancel workflow executions".to_string(),
                enabled: true,
                capabilities: vec![CapabilityConfig {
                    name: "aegis.workflow.cancel".to_string(),
                    skip_judge: false,
                    requires_approval: false,
                    binding_argument: None,
                    version_argument: None,
                    approval_summary: None,
                }],
                api_key: None,
            },
            BuiltinDispatcherConfig {
                name: "aegis.workflow.signal".to_string(),
                description: "Signal workflow executions".to_string(),
                enabled: true,
                capabilities: vec![CapabilityConfig {
                    name: "aegis.workflow.signal".to_string(),
                    skip_judge: false,
                    requires_approval: false,
                    binding_argument: None,
                    version_argument: None,
                    approval_summary: None,
                }],
                api_key: None,
            },
            BuiltinDispatcherConfig {
                name: "aegis.workflow.remove".to_string(),
                description: "Remove workflow executions".to_string(),
                enabled: true,
                capabilities: vec![CapabilityConfig {
                    name: "aegis.workflow.remove".to_string(),
                    skip_judge: false,
                    requires_approval: false,
                    binding_argument: None,
                    version_argument: None,
                    approval_summary: None,
                }],
                api_key: None,
            },
            BuiltinDispatcherConfig {
                name: "aegis.workflow.status".to_string(),
                description: "Inspect workflow execution state".to_string(),
                enabled: true,
                capabilities: vec![CapabilityConfig {
                    name: "aegis.workflow.status".to_string(),
                    skip_judge: true,
                    requires_approval: false,
                    binding_argument: None,
                    version_argument: None,
                    approval_summary: None,
                }],
                api_key: None,
            },
        ];

        let router = ToolRouter::new(builtins);
        let tools = router.list_tools().await.unwrap();

        assert!(tools
            .iter()
            .any(|tool| tool.name == "aegis.workflow.status"));
        assert!(tools
            .iter()
            .any(|tool| tool.name == "aegis.workflow.cancel"));
        assert!(tools
            .iter()
            .any(|tool| tool.name == "aegis.workflow.signal"));
        assert!(tools
            .iter()
            .any(|tool| tool.name == "aegis.workflow.remove"));
    }

    /// Regression: the three attachment-capable MCP tools must declare
    /// `attachments` as a top-level optional array in their input schemas
    /// so clients listing tools via `tools/list` can discover the field
    /// (ADR-113). Verified via serde_json Value traversal — not substring
    /// matching — so the structural shape is enforced.
    fn assert_attachments_property_shape(schema: &Value, tool_name: &str) {
        let attachments = &schema["properties"]["attachments"];
        assert!(
            attachments.is_object(),
            "{tool_name}: expected top-level `attachments` property of type object"
        );
        assert_eq!(
            attachments["type"].as_str(),
            Some("array"),
            "{tool_name}: attachments must be an array"
        );

        let items = &attachments["items"];
        assert!(
            items.is_object(),
            "{tool_name}: attachments.items must be an object schema"
        );
        assert_eq!(
            items["type"].as_str(),
            Some("object"),
            "{tool_name}: attachments.items.type must be 'object'"
        );

        let required = items["required"]
            .as_array()
            .unwrap_or_else(|| panic!("{tool_name}: attachments.items.required must be an array"));
        let required_names: Vec<&str> = required.iter().filter_map(|v| v.as_str()).collect();
        for field in ["volume_id", "path", "name", "mime_type", "size"] {
            assert!(
                required_names.contains(&field),
                "{tool_name}: attachments.items.required must include `{field}`, got {required_names:?}"
            );
        }

        let item_props = &items["properties"];
        assert!(
            item_props.is_object(),
            "{tool_name}: attachments.items.properties must be an object"
        );
        for (field, expected_type) in [
            ("volume_id", "string"),
            ("path", "string"),
            ("name", "string"),
            ("mime_type", "string"),
            ("size", "integer"),
            ("sha256", "string"),
        ] {
            assert_eq!(
                item_props[field]["type"].as_str(),
                Some(expected_type),
                "{tool_name}: attachments.items.properties.{field} must be of type `{expected_type}`"
            );
        }
    }

    #[tokio::test]
    async fn test_attachment_capable_tool_schemas_declare_attachments() {
        let builtins = vec![
            BuiltinDispatcherConfig {
                name: "aegis.task.execute".to_string(),
                description: "Starts a new agent execution (task)".to_string(),
                enabled: true,
                capabilities: vec![CapabilityConfig {
                    name: "aegis.task.execute".to_string(),
                    skip_judge: true,
                    requires_approval: false,
                    binding_argument: None,
                    version_argument: None,
                    approval_summary: None,
                }],
                api_key: None,
            },
            BuiltinDispatcherConfig {
                name: "aegis.agent.generate".to_string(),
                description: "Generates an Agent manifest from a natural-language intent."
                    .to_string(),
                enabled: true,
                capabilities: vec![CapabilityConfig {
                    name: "aegis.agent.generate".to_string(),
                    skip_judge: true,
                    requires_approval: false,
                    binding_argument: None,
                    version_argument: None,
                    approval_summary: None,
                }],
                api_key: None,
            },
            BuiltinDispatcherConfig {
                name: "aegis.execute.intent".to_string(),
                description: "Intent-to-execution pipeline".to_string(),
                enabled: true,
                capabilities: vec![CapabilityConfig {
                    name: "aegis.execute.intent".to_string(),
                    skip_judge: true,
                    requires_approval: false,
                    binding_argument: None,
                    version_argument: None,
                    approval_summary: None,
                }],
                api_key: None,
            },
        ];

        let router = ToolRouter::new(builtins);
        let tools = router.list_tools().await.unwrap();

        for tool_name in [
            "aegis.task.execute",
            "aegis.agent.generate",
            "aegis.execute.intent",
        ] {
            let tool = tools
                .iter()
                .find(|t| t.name == tool_name)
                .unwrap_or_else(|| panic!("expected `{tool_name}` to be advertised"));
            assert_attachments_property_shape(&tool.input_schema, tool_name);
        }
    }

    // -----------------------------------------------------------------------
    // Regression tests for the builtin tool registry consolidation.
    //
    // Prior to consolidation the registry was fragmented across four
    // separate constants (`BUILTIN_TOOL_DEFINITIONS` as `(name, description)`
    // tuples, plus three sibling `&[&str]` slices: `SKIP_JUDGE_TOOLS`,
    // `EDGE_EXECUTOR_TOOLS`, `FLEET_CAPABLE_TOOLS`). These tests freeze the
    // pre-consolidation membership of each sibling slice and assert that the
    // corresponding boolean flag on every consolidated `BuiltinToolDefinition`
    // remains `true`. They are deliberately written as test-as-checklist:
    // each list is hard-coded so future drift is caught here, not in
    // production.
    // -----------------------------------------------------------------------

    /// Pre-consolidation `SKIP_JUDGE_TOOLS` membership (frozen).
    const FROZEN_SKIP_JUDGE_TOOLS: &[&str] = &[
        "fs.read",
        "fs.list",
        "fs.grep",
        "fs.glob",
        // AEGIS ADR-145 S1: the structural search changes nothing on any
        // volume, added deliberately.
        "fs.search",
        "web.search",
        "web.fetch",
        "mail.list",
        "mail.read",
        "mail.attachment",
        "calendar.calendars",
        "calendar.list",
        "calendar.read",
        "aegis.schema.get",
        "aegis.schema.validate",
        "aegis.agent.create",
        "aegis.agent.update",
        // AEGIS ADR-148, Update of 2026-12-16: archive, unarchive and
        // versions change or read a row's status, never what runs.
        "aegis.agent.archive",
        "aegis.agent.unarchive",
        "aegis.agent.versions",
        "aegis.workflow.archive",
        "aegis.workflow.unarchive",
        "aegis.workflow.versions",
        // AEGIS ADR-148 A2: a run that ended leaves the lists and comes back,
        // and nothing is deleted, as for an agent and a workflow; added
        // deliberately.
        "aegis.workflow.executions.archive",
        "aegis.workflow.executions.unarchive",
        "aegis.task.archive",
        "aegis.task.unarchive",
        "aegis.workflow.create",
        "aegis.workflow.update",
        "aegis.workflow.list",
        "aegis.workflow.export",
        "aegis.workflow.validate",
        "aegis.workflow.status",
        "aegis.workflow.logs",
        "aegis.workflow.executions.list",
        "aegis.workflow.executions.get",
        "aegis.workflow.wait",
        "aegis.workflow.cancel",
        "aegis.workflow.signal",
        "aegis.workflow.remove",
        "aegis.workflow.search",
        "aegis.agent.list",
        "aegis.agent.export",
        "aegis.agent.logs",
        "aegis.agent.search",
        "aegis.task.status",
        "aegis.task.list",
        "aegis.task.logs",
        "aegis.task.wait",
        "aegis.agent.wait",
        "aegis.execute.status",
        "aegis.execute.wait",
        "aegis.tools.list",
        "aegis.tools.search",
        "aegis.system.info",
        "aegis.system.config",
        "aegis.runtime.list",
        "aegis.execution.file",
        "aegis.attachment.read",
        "aegis.edge.fleet.list",
        "aegis.edge.fleet.invoke",
        "aegis.edge.fleet.cancel",
        // AEGIS ADR-126 D4: a read-only status lookup, added deliberately.
        "aegis.approval.status",
        // AEGIS ADR-131 D2: the turn's goal tools, never an agent's inner
        // loop (no agent context admits them), added deliberately.
        "aegis.goal.create",
        "aegis.goal.evaluate",
        "aegis.goal.status",
        // AEGIS ADR-131 U33: the person's stop, called by the companion's
        // model or the person's page, never by an agent's inner loop (no
        // agent context admits it), added deliberately.
        "aegis.goal.cancel",
        // AEGIS ADR-135 D1f: the renderer's tool takes the judge choice
        // aegis.task.wait has, added deliberately.
        "aegis.document.render",
        // AEGIS ADR-136 G7: a run's read-only git tools, added
        // deliberately; commit and push stay judged.
        "aegis.git.status",
        // The person's git repository bindings, read only, added
        // deliberately.
        "aegis.git.list",
        "aegis.git.diff",
        // AEGIS ADR-139 N11: the schedule tools that only read, added
        // deliberately; create, update, pause, resume and delete stay judged.
        "aegis.schedule.list",
        "aegis.schedule.get",
        "aegis.schedule.runs",
        // ADR-157 D2: host state's reads (plan changes nothing).
        "aegis.host_state.get",
        "aegis.host_state.list",
        "aegis.host_state.validate",
        "aegis.host_state.plan",
        // ADR-157 D11: provider state's reads (plan changes nothing) and the
        // workspace's provider registrations, read only.
        "aegis.provider_state.get",
        "aegis.provider_state.list",
        "aegis.provider_state.validate",
        "aegis.provider_state.plan",
        "aegis.provider_state.provider.list",
        "aegis.provider_state.provider.get",
        // ADR-157 D10: a tenant's spokes, read only.
        "aegis.edge.spoke.list",
        "aegis.edge.spoke.get",
        // ADR-157 D10: a tenant's hub rings, read only.
        "aegis.edge.ring.list",
        "aegis.edge.ring.get",
        // ADR-157 D3: a host's facts, by named group; it takes no command
        // and no path.
        "aegis.edge.facts",
        // A tenant's secret names, never a value.
        "aegis.secret.list",
        // AEGIS ADR-164 W2: a tenant's workload identities, read only.
        "aegis.identity.list",
        // AEGIS ADR-174 D6, Update of 2026-12-22: a tenant's publish
        // bindings, read only.
        "aegis.publish.binding.list",
        // Carbon Forge ADR-0217 D3.9: a tenant's environments, read only.
        "aegis.environment.list",
    ];

    /// The fleet tools (ADR-117): coordination tools the controller runs.
    const FLEET_TOOLS: &[&str] = &[
        "aegis.edge.fleet.list",
        "aegis.edge.fleet.invoke",
        "aegis.edge.fleet.cancel",
    ];

    /// Pre-consolidation `FLEET_CAPABLE_TOOLS` membership (frozen).
    const FROZEN_FLEET_CAPABLE_TOOLS: &[&str] = &["aegis.edge.fleet.invoke"];

    /// `fs.search` is a builtin tool no judge reviews, with its schema
    /// (AEGIS ADR-145 S1, T2).
    #[test]
    fn fs_search_core_fs_search_is_a_skip_judge_builtin_with_its_schema() {
        let def = BuiltinToolDefinition::lookup("fs.search")
            .expect("fs.search is not in BUILTIN_TOOL_DEFINITIONS");
        assert!(def.skip_judge, "fs.search is judged");
        assert!(
            def.description.starts_with(
                "Search the files under path for needle, plain text and not a pattern."
            ),
            "{}",
            def.description
        );
        let schema = ToolRouter::schema_for_builtin("fs.search");
        assert_eq!(schema["required"], json!(["needle"]), "{schema}");
        for (key, kind) in [
            ("needle", "string"),
            ("path", "string"),
            ("exact_case", "boolean"),
            ("whole_word", "boolean"),
            ("file_type", "string"),
            ("include_ignored", "boolean"),
        ] {
            assert_eq!(schema["properties"][key]["type"], kind, "{key}: {schema}");
        }
    }

    /// ADR-157 D11: provider states and the workspace's provider
    /// registrations through MCP, each a builtin with its schema and its
    /// required fields; an apply waits for its person's approval whatever
    /// the deployment's configuration says.
    #[test]
    fn the_provider_state_tools_are_builtins_with_their_schemas() {
        let names = [
            ("aegis.provider_state.list", &[][..]),
            ("aegis.provider_state.get", &["name"][..]),
            ("aegis.provider_state.create", &["manifest_yaml"][..]),
            (
                "aegis.provider_state.update",
                &["name", "manifest_yaml"][..],
            ),
            ("aegis.provider_state.archive", &["name"][..]),
            ("aegis.provider_state.validate", &["manifest_yaml"][..]),
            ("aegis.provider_state.plan", &["name"][..]),
            ("aegis.provider_state.apply", &["name"][..]),
            ("aegis.provider_state.provider.list", &[][..]),
            ("aegis.provider_state.provider.get", &["name"][..]),
            ("aegis.provider_state.provider.put", &["registration"][..]),
            ("aegis.provider_state.provider.delete", &["name"][..]),
        ];
        for (name, required) in names {
            let def = BuiltinToolDefinition::lookup(name)
                .unwrap_or_else(|| panic!("{name} is not in BUILTIN_TOOL_DEFINITIONS"));
            let schema = ToolRouter::schema_for_builtin(name);
            assert_eq!(schema["type"], "object", "{name}: {schema}");
            let want: Vec<&str> = required.to_vec();
            let have: Vec<&str> = schema["required"]
                .as_array()
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            assert_eq!(have, want, "{name}: {schema}");
            assert_eq!(
                crate::domain::mcp::ToolInputContract::required_fields(name),
                required,
                "{name}"
            );
            assert_eq!(
                def.requires_approval,
                name == "aegis.provider_state.apply",
                "{name}"
            );
        }
        let put = ToolRouter::schema_for_builtin("aegis.provider_state.provider.put");
        assert_eq!(put["properties"]["registration"]["type"], "object", "{put}");
        // A registration of REST operations names no server.
        assert_eq!(
            put["properties"]["registration"]["required"],
            json!(["name", "kinds"]),
            "{put}"
        );
    }

    #[test]
    fn every_skip_judge_tool_in_old_list_remains_skip_judge() {
        for name in FROZEN_SKIP_JUDGE_TOOLS {
            let def = BuiltinToolDefinition::lookup(name).unwrap_or_else(|| {
                panic!(
                    "tool `{name}` from frozen SKIP_JUDGE_TOOLS list is missing from \
                     BUILTIN_TOOL_DEFINITIONS"
                )
            });
            assert!(
                def.skip_judge,
                "tool `{name}` was in SKIP_JUDGE_TOOLS before consolidation but \
                 BuiltinToolDefinition::skip_judge is now false — regression!"
            );
        }
    }

    /// The fleet tools run on the controller, which resolves the targets and
    /// fans out (ADR-117; DEC-117 clause 7): none advertises
    /// `executor: edge`.
    #[tokio::test]
    async fn the_fleet_tools_run_on_the_controller() {
        let tools = ToolRouter::new(vec![]).list_tools().await.unwrap();
        for name in FLEET_TOOLS {
            let def = BuiltinToolDefinition::lookup(name).unwrap_or_else(|| {
                panic!("tool `{name}` is missing from BUILTIN_TOOL_DEFINITIONS")
            });
            assert!(!def.edge_executor, "{name} is marked edge_executor");
            let listed = tools
                .iter()
                .find(|t| t.name == *name)
                .unwrap_or_else(|| panic!("{name} is not listed"));
            assert_eq!(listed.executor, None, "{name} advertises an executor");
            assert!(runs_on_the_controller(name), "{name}");
        }
        assert!(!runs_on_the_controller("cmd.run"));
        assert!(!runs_on_the_controller("host.apply"));
    }

    #[test]
    fn every_fleet_capable_tool_in_old_list_remains_fleet_capable() {
        for name in FROZEN_FLEET_CAPABLE_TOOLS {
            let def = BuiltinToolDefinition::lookup(name).unwrap_or_else(|| {
                panic!(
                    "tool `{name}` from frozen FLEET_CAPABLE_TOOLS list is missing from \
                     BUILTIN_TOOL_DEFINITIONS"
                )
            });
            assert!(
                def.fleet_capable,
                "tool `{name}` was in FLEET_CAPABLE_TOOLS before consolidation but \
                 BuiltinToolDefinition::fleet_capable is now false — regression!"
            );
        }
    }

    #[test]
    fn no_unexpected_skip_judge_flags_outside_frozen_set() {
        // Every tool with `skip_judge == true` in the registry must appear in
        // the frozen pre-consolidation list. Catches the inverse drift:
        // accidentally flagging a tool that was previously NOT skip-judge.
        let frozen: std::collections::HashSet<&str> =
            FROZEN_SKIP_JUDGE_TOOLS.iter().copied().collect();
        for def in BUILTIN_TOOL_DEFINITIONS {
            if def.skip_judge {
                assert!(
                    frozen.contains(def.name),
                    "tool `{}` is now flagged skip_judge but was not in the frozen \
                     pre-consolidation list — was this an intentional behavior change?",
                    def.name,
                );
            }
        }
    }

    // ── The per-tool operator gate (AEGIS security-audits/014 §5, B) ──

    use crate::domain::iam::tenant_scope::{EscalationScope, TenantScope};
    use crate::domain::iam::{AegisRole, IdentityKind, ZaruTier};
    use crate::domain::tenant::TenantId;

    fn scope_of(identity_kind: IdentityKind) -> TenantScope {
        TenantScope::new(TenantId::consumer(), identity_kind)
    }

    fn consumer_user() -> TenantScope {
        scope_of(IdentityKind::ConsumerUser {
            zaru_tier: ZaruTier::Enterprise,
            tenant_id: TenantId::consumer(),
        })
    }

    fn tenant_user() -> TenantScope {
        scope_of(IdentityKind::TenantUser {
            tenant_slug: "acme".to_string(),
        })
    }

    fn operator() -> TenantScope {
        scope_of(IdentityKind::Operator {
            aegis_role: AegisRole::Operator,
        })
    }

    /// The tools the gate is asked about: every built-in tool.
    fn operator_only_tools() -> Vec<&'static str> {
        BUILTIN_TOOL_DEFINITIONS
            .iter()
            .filter(|def| def.operator_only)
            .map(|def| def.name)
            .collect()
    }

    /// The two tools 014 found a tenant user must not reach are marked.
    #[test]
    fn system_info_and_system_config_are_marked_operator_only() {
        for tool in ["aegis.system.info", "aegis.system.config"] {
            assert!(ToolRouter::builtin_is_operator_only(tool), "{tool}");
        }
    }

    /// A tenant user is mapped to the operator's context today (014 §3):
    /// the gate refuses them the operator-only tools there all the same.
    #[test]
    fn a_tenant_user_is_refused_operator_only_tools_even_in_the_operator_context() {
        for tool in operator_only_tools() {
            assert!(
                !ToolRouter::operator_gate_admits(&tenant_user(), OPERATOR_CONTEXT, tool),
                "{tool}"
            );
        }
    }

    /// A consumer user is refused the operator-only tools, in their own
    /// tier's context and in the operator's.
    #[test]
    fn a_consumer_user_is_refused_operator_only_tools() {
        for tool in operator_only_tools() {
            for context in ["zaru-enterprise", OPERATOR_CONTEXT] {
                assert!(
                    !ToolRouter::operator_gate_admits(&consumer_user(), context, tool),
                    "{tool} in {context}"
                );
            }
        }
    }

    /// A service account is not an operator: refused the operator-only tools.
    #[test]
    fn a_service_account_is_refused_operator_only_tools() {
        let service_account = scope_of(IdentityKind::ServiceAccount {
            client_id: "aegis-temporal-worker".to_string(),
        });
        for tool in operator_only_tools() {
            assert!(
                !ToolRouter::operator_gate_admits(&service_account, OPERATOR_CONTEXT, tool),
                "{tool}"
            );
        }
    }

    /// An operator in the operator's context is admitted to the
    /// operator-only tools; outside it, they are refused.
    #[test]
    fn an_operator_is_admitted_to_operator_only_tools() {
        for tool in operator_only_tools() {
            assert!(
                ToolRouter::operator_gate_admits(&operator(), OPERATOR_CONTEXT, tool),
                "{tool}"
            );
        }
    }

    #[test]
    fn an_operator_outside_the_operator_context_is_refused_operator_only_tools() {
        for tool in operator_only_tools() {
            assert!(
                !ToolRouter::operator_gate_admits(&operator(), "zaru-enterprise", tool),
                "{tool}"
            );
        }
    }

    /// An escalated consumer's call reaches dispatch as a consumer under an
    /// active escalation (AEGIS ADR-129 D14): admitted in the operator's
    /// context.
    #[test]
    fn an_escalated_session_is_admitted_to_operator_only_tools() {
        let escalated = consumer_user().with_operator_escalation(EscalationScope {
            aegis_role: AegisRole::Operator,
        });
        for tool in operator_only_tools() {
            assert!(
                ToolRouter::operator_gate_admits(&escalated, OPERATOR_CONTEXT, tool),
                "{tool}"
            );
        }
    }

    /// The guard, derived from the gate: for every built-in tool, a consumer
    /// user and a tenant user are refused exactly when the tool is marked
    /// operator-only, in the operator's context and in a consumer's.
    #[test]
    fn gate_refuses_exactly_the_operator_only_tools_for_non_operators() {
        let mut wrong = Vec::new();
        for def in BUILTIN_TOOL_DEFINITIONS {
            for (who, scope) in [
                ("consumer user", consumer_user()),
                ("tenant user", tenant_user()),
            ] {
                for context in [OPERATOR_CONTEXT, "zaru-enterprise"] {
                    let refused = !ToolRouter::operator_gate_admits(&scope, context, def.name);
                    if refused != def.operator_only {
                        wrong.push(format!(
                            "{} for a {who} in {context}: refused {refused}, operator_only {}",
                            def.name, def.operator_only
                        ));
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn is_supported_builtin_workflow_tool_derives_from_registry() {
        // Every aegis.workflow.* / aegis.execute.* tool present in the
        // canonical registry must be reported as supported.
        for def in BUILTIN_TOOL_DEFINITIONS {
            if def.name.starts_with("aegis.workflow.") || def.name.starts_with("aegis.execute.") {
                assert!(
                    ToolRouter::is_supported_builtin_workflow_tool(def.name),
                    "registry-listed tool `{}` should be reported as a supported \
                     builtin workflow tool",
                    def.name,
                );
            }
        }

        // Nonsense names with the right prefix must be rejected.
        assert!(!ToolRouter::is_supported_builtin_workflow_tool(
            "aegis.workflow.does_not_exist"
        ));
        assert!(!ToolRouter::is_supported_builtin_workflow_tool(
            "aegis.execute.bogus"
        ));

        // Non-prefix tools must be rejected even if they are in the registry.
        assert!(!ToolRouter::is_supported_builtin_workflow_tool("cmd.run"));
        assert!(!ToolRouter::is_supported_builtin_workflow_tool("fs.read"));

        // Wholly unknown tool names must be rejected.
        assert!(!ToolRouter::is_supported_builtin_workflow_tool(
            "totally.unrelated.tool"
        ));
    }

    /// AEGIS ADR-141 F2a: each starting tool advertises `repositories` in
    /// both forms, a binding by its id and a repository by its URL.
    #[test]
    fn the_starting_tools_advertise_repositories_by_binding_and_by_url() {
        let mut missing = Vec::new();
        for tool in [
            "aegis.task.execute",
            "aegis.agent.generate",
            "aegis.execute.intent",
            "aegis.workflow.generate",
            "aegis.workflow.run",
        ] {
            let schema = ToolRouter::schema_for_builtin(tool);
            let forms = &schema["properties"]["repositories"]["items"]["oneOf"];
            let required: Vec<&Value> = forms
                .as_array()
                .map(|forms| forms.iter().map(|form| &form["required"]).collect())
                .unwrap_or_default();
            if schema["properties"]["repositories"]["type"] != "array"
                || required != [&json!(["binding_id"]), &json!(["url"])]
                || forms[1]["properties"]["ref"]["type"] != "string"
                || forms[1]["properties"]["branch"]["type"] != "string"
                || forms[0]["properties"]["branch"]["type"] != "string"
            {
                missing.push(tool);
            }
        }
        assert!(
            missing.is_empty(),
            "these starting tools do not advertise repositories in both forms: {missing:?}"
        );
    }

    /// `fs.read` declares the line range it honours: one-based, inclusive,
    /// both optional, with `path` still the only required argument.
    #[test]
    fn fs_read_schema_declares_its_one_based_inclusive_line_range() {
        let schema = ToolRouter::schema_for_builtin("fs.read");
        assert_eq!(schema["required"], json!(["path"]));
        for key in ["line_start", "line_end"] {
            let property = &schema["properties"][key];
            assert_eq!(
                property["type"],
                json!("integer"),
                "fs.read's schema must declare {key} as an integer, got {schema}"
            );
            assert_eq!(property["minimum"], json!(1), "{key} is one-based");
        }
        let start = schema["properties"]["line_start"]["description"]
            .as_str()
            .unwrap_or_default();
        let end = schema["properties"]["line_end"]["description"]
            .as_str()
            .unwrap_or_default();
        assert!(start.contains("counted from 1"), "line_start: {start}");
        assert!(end.contains("included"), "line_end: {end}");
    }

    #[test]
    fn schema_for_builtin_returns_specific_schema_for_known_tool() {
        // aegis.workflow.create — manifest_yaml must be required.
        let wf_create = ToolRouter::schema_for_builtin("aegis.workflow.create");
        assert_eq!(wf_create["type"], json!("object"));
        let wf_required = wf_create["required"]
            .as_array()
            .expect("aegis.workflow.create must declare a `required` array");
        assert!(
            wf_required
                .iter()
                .any(|v| v.as_str() == Some("manifest_yaml")),
            "aegis.workflow.create.required must include `manifest_yaml`, got {wf_required:?}"
        );
        assert!(
            wf_create["properties"]["manifest_yaml"].is_object(),
            "aegis.workflow.create.properties.manifest_yaml must exist"
        );

        // aegis.runtime.list — properties.language is the only declared field.
        let rt_list = ToolRouter::schema_for_builtin("aegis.runtime.list");
        assert_eq!(rt_list["type"], json!("object"));
        assert!(
            rt_list["properties"]["language"].is_object(),
            "aegis.runtime.list.properties.language must exist"
        );

        // cmd.run — `command` required.
        let cmd_run = ToolRouter::schema_for_builtin("cmd.run");
        let cmd_required = cmd_run["required"]
            .as_array()
            .expect("cmd.run must declare a `required` array");
        assert!(cmd_required.iter().any(|v| v.as_str() == Some("command")));
    }

    /// The model reads this schema as the function's `parameters`; on
    /// 2026-10-01 it declared only `command`, and the model sent
    /// `env_additions` and `args` as JSON-encoded strings.
    #[test]
    fn cmd_run_schema_declares_args_and_env_additions_shapes() {
        let cmd_run = ToolRouter::schema_for_builtin("cmd.run");
        let props = &cmd_run["properties"];
        assert_eq!(
            props["args"]["type"],
            json!("array"),
            "cmd.run schema: {cmd_run}"
        );
        assert_eq!(
            props["args"]["items"]["type"],
            json!("string"),
            "cmd.run schema: {cmd_run}"
        );
        assert_eq!(
            props["env_additions"]["type"],
            json!("object"),
            "cmd.run schema: {cmd_run}"
        );
        assert_eq!(
            props["env_additions"]["additionalProperties"]["type"],
            json!("string"),
            "cmd.run schema: {cmd_run}"
        );
        let env_desc = props["env_additions"]["description"]
            .as_str()
            .expect("env_additions must carry a description");
        assert!(
            env_desc.contains("not a JSON string"),
            "env_additions description: {env_desc}"
        );
    }

    /// `cmd.run` says that `command` is a program found on PATH and that no
    /// shell runs unless one is named: on Forge run `c0d37ca8` the coder,
    /// told it "Executes a shell command", sent `command: "bash"` with
    /// `args: ["tail", …]`, and every call exited 126.
    #[test]
    fn cmd_run_says_command_is_a_program_and_names_sh_for_a_shell_line() {
        let mut complaints = Vec::new();
        let description = BuiltinToolDefinition::lookup("cmd.run")
            .expect("cmd.run is a builtin")
            .description;
        let expected = "Runs a program inside the agent's container. `command` is the program, found on PATH; no shell runs unless you name one. `args` are that program's arguments: to run a shell line, use command \"sh\" and args [\"-c\", \"<line>\"].";
        if description != expected {
            complaints.push(format!("cmd.run's description is {description:?}"));
        }
        let cmd_run = ToolRouter::schema_for_builtin("cmd.run");
        let props = &cmd_run["properties"];
        if props["command"]["description"] != "The program to run (found on PATH), not a shell line"
        {
            complaints.push(format!(
                "command's description is {}",
                props["command"]["description"]
            ));
        }
        let args = props["args"]["description"].as_str().unwrap_or_default();
        if !args.contains("[\"-c\", \"echo ok\"] with command \"sh\"") || args.contains("env") {
            complaints.push(format!("args' description is {args:?}"));
        }
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }

    /// AEGIS ADR-040, Update of 2026-10-06, R2: `cmd.run` declares `stdin`,
    /// an optional string, so the model can feed a script that reads it.
    #[test]
    fn cmd_run_schema_declares_optional_stdin_string() {
        let cmd_run = ToolRouter::schema_for_builtin("cmd.run");
        assert_eq!(
            cmd_run["properties"]["stdin"]["type"],
            json!("string"),
            "cmd.run schema does not declare stdin as a string: {cmd_run}"
        );
        let desc = cmd_run["properties"]["stdin"]["description"]
            .as_str()
            .expect("stdin must carry a description");
        assert!(desc.contains("standard input"), "stdin description: {desc}");
        assert!(
            !cmd_run["required"]
                .as_array()
                .expect("required")
                .iter()
                .any(|v| v.as_str() == Some("stdin")),
            "stdin must be optional: {cmd_run}"
        );
    }

    /// The Forge run `7a237b3a`'s coder (2026-10-13) sent `path` for the
    /// directory to run in, which the schema never named; `cmd.run` takes
    /// `cwd`, `timeout_secs` and `max_output_bytes`, and the schema declares
    /// each, optional, with its type.
    #[test]
    fn cmd_run_schema_declares_cwd_timeout_secs_and_max_output_bytes() {
        let cmd_run = ToolRouter::schema_for_builtin("cmd.run");
        let props = &cmd_run["properties"];
        assert_eq!(
            props["cwd"]["type"],
            json!("string"),
            "cmd.run schema does not declare cwd as a string: {cmd_run}"
        );
        let cwd_desc = props["cwd"]["description"]
            .as_str()
            .expect("cwd must carry a description");
        assert!(
            cwd_desc.contains("/workspace"),
            "cwd description: {cwd_desc}"
        );
        for field in ["timeout_secs", "max_output_bytes"] {
            assert_eq!(
                props[field]["type"],
                json!("integer"),
                "cmd.run schema does not declare {field} as an integer: {cmd_run}"
            );
            assert!(
                props[field]["description"].is_string(),
                "{field} must carry a description: {cmd_run}"
            );
        }
        let required = cmd_run["required"].as_array().expect("required");
        for field in ["cwd", "timeout_secs", "max_output_bytes"] {
            assert!(
                !required.iter().any(|v| v.as_str() == Some(field)),
                "{field} must be optional: {cmd_run}"
            );
        }
    }

    #[test]
    fn schema_for_builtin_returns_empty_object_for_unknown_tool() {
        let bogus = ToolRouter::schema_for_builtin("totally.unknown.tool");
        assert_eq!(bogus, json!({ "type": "object" }));
    }

    /// web.fetch's schema and description state the bound on what one call
    /// returns and the argument that reads on (AEGIS ADR-124, the measured
    /// Update of 2026-10-01).
    #[test]
    fn web_fetch_schema_states_the_bound_and_the_offset_argument() {
        use crate::application::tools::builtin_web::WEB_FETCH_MAX_CHARS;
        let bound = "50,000";
        assert_eq!(WEB_FETCH_MAX_CHARS, 50_000, "the stated bound is the bound");

        let schema = ToolRouter::schema_for_builtin("web.fetch");
        let offset = &schema["properties"]["offset"];
        assert_eq!(offset["type"], json!("integer"), "schema: {schema}");
        assert_eq!(offset["minimum"], json!(0), "schema: {schema}");
        let offset_doc = offset["description"].as_str().unwrap_or_default();
        assert!(
            offset_doc.contains(bound) && offset_doc.contains("next_offset"),
            "the offset argument states the bound and how to read on: {offset_doc}"
        );
        assert_eq!(schema["required"], json!(["url"]), "offset is optional");

        let description = BUILTIN_TOOL_DEFINITIONS
            .iter()
            .find(|d| d.name == "web.fetch")
            .expect("web.fetch is a builtin")
            .description;
        assert!(
            description.contains(bound) && description.contains("offset"),
            "the description states the bound and the offset argument: {description}"
        );
    }

    fn tool_capabilities(yaml: &str) -> Vec<ToolCapabilityConfig> {
        serde_yaml::from_str(yaml).expect("spec.tool_capabilities entries parse")
    }

    /// AEGIS ADR-126 D1: a capability entry of the node configuration gates
    /// its tool, a builtin dispatcher's or a `spec.tool_capabilities` entry
    /// whose pattern matches; with no entry only the catalogue's marked
    /// tools, `mail.send` and `mail.reply` (AEGIS ADR-125's Update of
    /// 2026-10-07 (3) clause 12), `mail.delete` (its Update of 2026-10-08
    /// (4) clause 20), `mail.archive` and `mail.forward` (its Update of
    /// 2026-10-08 (5) clauses 29 and 35), the four calendar writes (AEGIS ADR-138 K7),
    /// a push, `aegis.git.push` (AEGIS ADR-136 G8), and a
    /// workflow's landing, `aegis.git.land` (AEGIS ADR-141 F8) and
    /// `aegis.tree.land` (AEGIS ADR-147 C5), are gated, and an entry without
    /// the flag does not gate.
    #[test]
    fn requires_approval_follows_capability_entries_of_the_node_configuration() {
        let plain = ToolRouter::new(ToolRouter::builtin_dispatchers());
        for def in BUILTIN_TOOL_DEFINITIONS {
            let marked = matches!(
                def.name,
                "mail.send"
                    | "mail.reply"
                    | "mail.delete"
                    | "mail.archive"
                    | "mail.forward"
                    | "calendar.create"
                    | "calendar.update"
                    | "calendar.delete"
                    | "calendar.respond"
                    | "aegis.git.push"
                    | "aegis.git.land"
                    | "aegis.tree.land"
                    | "aegis.archive.push"
                    | "aegis.edge.spoke.register"
                    | "aegis.edge.spoke.bootstrap"
                    | "aegis.edge.daemon.release"
                    | "aegis.provider_state.apply"
                    | "aegis.secret.write"
                    | "aegis.secret.delete"
                    | "aegis.host_state.apply"
                    | "aegis.edge.fleet.invoke"
                    | "aegis.identity.issuer.put"
                    | "aegis.identity.issuer.delete"
                    | "aegis.identity.binding.put"
                    | "aegis.identity.binding.delete"
                    | "aegis.publish.binding.put"
                    | "aegis.publish.binding.delete"
                    | "aegis.environment.put"
                    | "aegis.environment.delete"
            );
            assert_eq!(
                plain.requires_approval(def.name),
                marked,
                "{} is gated: {}, with no capability entry",
                def.name,
                plain.requires_approval(def.name)
            );
        }

        let dispatchers = vec![BuiltinDispatcherConfig {
            name: "aegis.system.info".to_string(),
            description: "info".to_string(),
            enabled: true,
            capabilities: vec![CapabilityConfig {
                name: "aegis.system.info".to_string(),
                skip_judge: true,
                requires_approval: true,
                binding_argument: None,
                version_argument: None,
                approval_summary: None,
            }],
            api_key: None,
        }];
        let gated = ToolRouter::new(dispatchers).with_tool_capabilities(&tool_capabilities(
            "- tool_pattern: gmail.send\n  requires_approval: true\n- tool_pattern: gmail.list\n",
        ));
        assert!(gated.requires_approval("aegis.system.info"));
        assert!(gated.requires_approval("gmail.send"));
        assert!(!gated.requires_approval("gmail.list"));
        assert!(!gated.requires_approval("fs.read"));
    }

    /// A host's apply and a fleet invoke change hosts as root, so they wait
    /// for their person on every node, whatever its configuration says: a
    /// node built from the shipped minimal configuration gates both.
    #[test]
    fn a_node_on_the_shipped_minimal_configuration_gates_a_host_apply_and_a_fleet_invoke() {
        let config = crate::domain::node_config::NodeConfigManifest::from_yaml_str(include_str!(
            "../../../../cli/templates/config-minimal.yaml"
        ))
        .expect("the shipped minimal configuration parses");
        let mut dispatchers = config.spec.builtin_dispatchers.clone().unwrap_or_default();
        for builtin in ToolRouter::builtin_dispatchers() {
            if !dispatchers.iter().any(|d| d.name == builtin.name) {
                dispatchers.push(builtin);
            }
        }
        let router = ToolRouter::new(dispatchers)
            .with_tool_capabilities(config.spec.tool_capabilities.as_deref().unwrap_or_default());
        for tool in ["aegis.host_state.apply", "aegis.edge.fleet.invoke"] {
            assert!(
                router.requires_approval(tool),
                "{tool} runs with no approval on a node built from config-minimal.yaml"
            );
        }
    }

    /// Every push waits for its person (AEGIS ADR-136 G8), on a node built
    /// from the shipped minimal configuration as on any other.
    #[test]
    fn a_node_on_the_shipped_minimal_configuration_gates_a_push() {
        let config = crate::domain::node_config::NodeConfigManifest::from_yaml_str(include_str!(
            "../../../../cli/templates/config-minimal.yaml"
        ))
        .expect("the shipped minimal configuration parses");
        let mut dispatchers = config.spec.builtin_dispatchers.clone().unwrap_or_default();
        for builtin in ToolRouter::builtin_dispatchers() {
            if !dispatchers.iter().any(|d| d.name == builtin.name) {
                dispatchers.push(builtin);
            }
        }
        let router = ToolRouter::new(dispatchers)
            .with_tool_capabilities(config.spec.tool_capabilities.as_deref().unwrap_or_default());
        assert!(
            router.requires_approval("aegis.git.push"),
            "a push does not wait for its person on a node built from config-minimal.yaml"
        );
    }

    /// ADR-132's Update (the coordinator's settlement of C1): a tool the
    /// orchestrator does not serve, such as a SEAL gateway tool of a remote
    /// server, is gated by a `spec.tool_capabilities` pattern with no server
    /// entry; `<prefix>.*` matches the tools under `<prefix>.` and no other.
    #[test]
    fn a_gateway_tool_matched_by_a_pattern_is_gated() {
        let router = ToolRouter::new(ToolRouter::builtin_dispatchers()).with_tool_capabilities(
            &tool_capabilities(
                "- tool_pattern: nuclear-notes.pages.*\n  requires_approval: true\n- tool_pattern: nuclear-notes.search.literal\n  requires_approval: true\n",
            ),
        );
        assert!(router.requires_approval("nuclear-notes.pages.create"));
        assert!(router.requires_approval("nuclear-notes.pages.apply_patch"));
        assert!(router.requires_approval("nuclear-notes.search.literal"));
        assert!(!router.requires_approval("nuclear-notes.search.global"));
        assert!(!router.requires_approval("nuclear-notes.pagesx.create"));
        assert!(!router.requires_approval("nuclear-notes.pages"));

        let everything = ToolRouter::new(ToolRouter::builtin_dispatchers()).with_tool_capabilities(
            &tool_capabilities("- tool_pattern: \"*\"\n  requires_approval: true\n"),
        );
        assert!(everything.requires_approval("any.tool"));
    }

    /// `spec.tool_capabilities` refuses a key it does not know, so a key
    /// that once lived on an MCP server entry is not silently dropped.
    #[test]
    fn a_tool_capability_entry_with_an_unknown_key_is_refused() {
        let parsed: Result<Vec<ToolCapabilityConfig>, _> =
            serde_yaml::from_str("- tool_pattern: chat.post\n  skip_judge: true\n");
        assert!(parsed.is_err());
    }

    /// AEGIS ADR-151 P1 (DEC-151 clause 3): a `version_argument` naming an
    /// argument its tool's input schema does not have is refused when the
    /// configuration loads, naming the tool and the argument; one the
    /// schema has passes, and so does one on a tool whose schema the
    /// orchestrator does not hold. The key reaches the gate's contract.
    #[test]
    fn a_version_argument_the_tools_schema_lacks_is_refused_by_name() {
        let with = |argument: &str| {
            let mut dispatchers = ToolRouter::builtin_dispatchers();
            for cap in dispatchers
                .iter_mut()
                .flat_map(|d| d.capabilities.iter_mut())
            {
                if cap.name == "cmd.run" {
                    cap.version_argument = Some(argument.to_string());
                }
            }
            ToolRouter::new(dispatchers)
        };
        let refusal = with("revision")
            .check_version_arguments()
            .expect_err("cmd.run has no argument named revision");
        assert!(
            refusal.contains("cmd.run") && refusal.contains("revision"),
            "{refusal}"
        );
        assert_eq!(with("command").check_version_arguments(), Ok(()));
        assert_eq!(
            with("command")
                .approval_contract("cmd.run")
                .version_argument,
            Some("command".to_string())
        );

        let remote = ToolRouter::new(ToolRouter::builtin_dispatchers()).with_tool_capabilities(
            &tool_capabilities(
                "- tool_pattern: notes.pages.update\n  requires_approval: true\n  version_argument: expected_revision_id\n",
            ),
        );
        assert_eq!(remote.check_version_arguments(), Ok(()));
        assert_eq!(
            remote
                .approval_contract("notes.pages.update")
                .version_argument,
            Some("expected_revision_id".to_string())
        );
    }

    /// ADR-126, Update of 2026-10-04, clause 1: the gate's keys come from the
    /// tool's capability entry, a builtin dispatcher's or the first matching
    /// `spec.tool_capabilities` entry; a tool whose entry declares none gets
    /// the empty contract.
    #[test]
    fn approval_contract_comes_from_the_capability_entry() {
        let router = ToolRouter::new(ToolRouter::builtin_dispatchers()).with_tool_capabilities(
            &tool_capabilities(
                "- tool_pattern: chat.post\n  requires_approval: true\n  binding_argument: workspace\n  approval_summary: [channel, text]\n- tool_pattern: chat.*\n  binding_argument: other\n- tool_pattern: chat.list\n",
            ),
        );
        assert_eq!(
            router.approval_contract("chat.post"),
            ApprovalContract {
                binding_argument: Some("workspace".to_string()),
                version_argument: None,
                approval_summary: Some(vec!["channel".to_string(), "text".to_string()]),
            }
        );
        assert_eq!(
            router.approval_contract("chat.edit"),
            ApprovalContract {
                binding_argument: Some("other".to_string()),
                version_argument: None,
                approval_summary: None,
            }
        );
        assert!(router.approval_contract("fs.write").is_empty());
        // ADR-125's Update of 2026-10-07 (3) clause 12: the input contract's
        // declaration, whatever the capability entries say.
        assert_eq!(
            router.approval_contract("mail.send"),
            ApprovalContract {
                binding_argument: Some("mailbox".to_string()),
                version_argument: None,
                approval_summary: Some(
                    ["mailbox", "to", "cc", "subject", "body", "attachment_names"]
                        .iter()
                        .map(|s| s.to_string())
                        .collect()
                ),
            }
        );
    }

    /// The wait tools' `timeout_seconds` descriptions state the default their
    /// handlers apply: aegis.task.wait and its alias aegis.agent.wait wait 600
    /// seconds when none is given (`invoke_aegis_task_wait_tool`), and
    /// aegis.workflow.wait and aegis.execute.wait 300.
    #[test]
    fn the_wait_tools_describe_the_timeout_default_their_handlers_apply() {
        let mut wrong = Vec::new();
        for (tool, said, not_said) in [
            ("aegis.task.wait", "(default 600)", "(default 300)"),
            ("aegis.agent.wait", "(default 600)", "(default 300)"),
            ("aegis.workflow.wait", "(default: 300)", "600"),
            ("aegis.execute.wait", "(default: 300)", "600"),
        ] {
            let schema = ToolRouter::schema_for_builtin(tool);
            let description = schema["properties"]["timeout_seconds"]["description"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            if !description.contains(said) || description.contains(not_said) {
                wrong.push(format!(
                    "{tool}: timeout_seconds reads {description:?}, expected it to say {said:?}"
                ));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// `aegis.workflow.create` answers at once with the run that judges and
    /// registers the manifest: its description and its answer tell a caller,
    /// a model that may not know the flow, to call `aegis.workflow.wait`
    /// with that run's `execution_id`.
    #[test]
    fn workflow_create_tells_its_caller_to_wait_on_the_run() {
        let create = ToolRouter::builtin_dispatchers()
            .into_iter()
            .find(|d| d.name == "aegis.workflow.create")
            .expect("aegis.workflow.create is a builtin");
        assert!(
            create.description.contains("aegis.workflow.wait")
                && create.description.contains("execution_id"),
            "{}",
            create.description
        );
    }
}
