// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The first hosted image builder (AEGIS ADR-174)
//!
//! An `image.build` state runs through the node's own rootless engine, on a
//! node configured as a build host for the one tenant it names (D1, D2).
//! Before any work the orchestrator refuses a node that is no build host, a
//! rootful engine and another tenant's build (D1, D2), and reads the build
//! file: every `FROM` names an image by digest, a stage built earlier in the
//! same file, or `scratch` (D4), and no `RUN` names the host's network (D5).
//! The file is written in one plain form, `check_build_file`.
//! The output is the image's content address on
//! the build host, or under a publish binding its registry reference by
//! digest (D6).

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::domain::node_config::ImageBuildsConfig;
use crate::domain::shared_kernel::TenantId;

/// How the node's container engine runs. Only a rootless one builds (D1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineMode {
    /// The engine runs as an unprivileged user, in its own user namespace.
    Rootless,
    /// The engine runs as root.
    Rootful,
}

/// Whether node `node` may run an `image.build` state for `tenant`: `Ok`,
/// or the sentence the state is refused with before any work (D1, D2).
///
/// `config` is the node's `spec.image_builds`: absent, the node is no build
/// host. A rootful engine never builds. A build host serves the one tenant
/// its configuration names.
pub fn admit_build(
    node: &str,
    config: Option<&ImageBuildsConfig>,
    engine: EngineMode,
    tenant: &TenantId,
) -> Result<(), String> {
    let Some(config) = config else {
        return Err(format!(
            "Node {node} is not a build host: an image.build state runs only on a node whose configuration sets spec.image_builds."
        ));
    };
    if engine == EngineMode::Rootful {
        return Err(format!(
            "Node {node}'s container engine runs as root: an image.build state runs only on a rootless engine."
        ));
    }
    if config.tenant != tenant.as_str() {
        return Err(format!(
            "Node {node} builds images for tenant {} only: tenant {tenant}'s image.build state does not run there.",
            config.tenant
        ));
    }
    Ok(())
}

/// The most one build may use of its build host (D7, Update of 2026-12-24,
/// second).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildLimits {
    pub memory_bytes: u64,
    /// In thousandths of a CPU.
    pub cpu_millis: u32,
}

impl Default for BuildLimits {
    /// What a build may use where the host's configuration names nothing.
    fn default() -> Self {
        Self {
            memory_bytes: 2 * GIB,
            cpu_millis: 1_000,
        }
    }
}

const MIB: u64 = 1_048_576;
const GIB: u64 = 1_024 * MIB;

impl BuildLimits {
    /// What node `node`'s `spec.image_builds` allows a build. A value that
    /// cannot be read is refused in its own sentence: it never means that a
    /// build has no limit.
    pub fn of(node: &str, config: &ImageBuildsConfig) -> Result<Self, String> {
        let unnamed = Self::default();
        let memory_bytes = match config.memory.as_deref() {
            None => unnamed.memory_bytes,
            Some(named) => memory_bytes(named).ok_or_else(|| {
                format!(
                    "Node {node} builds no image: its spec.image_builds.memory '{named}' is not a whole number of Mi or Gi above zero."
                )
            })?,
        };
        let cpu_millis = match config.cpu {
            None => unnamed.cpu_millis,
            Some(0) => {
                return Err(format!(
                    "Node {node} builds no image: its spec.image_builds.cpu is 0."
                ))
            }
            Some(named) => named,
        };
        Ok(Self {
            memory_bytes,
            cpu_millis,
        })
    }

    /// The memory, as a sentence names it: `2 GiB`, `1536 MiB`.
    pub fn memory(&self) -> String {
        if self.memory_bytes.is_multiple_of(GIB) {
            format!("{} GiB", self.memory_bytes / GIB)
        } else {
            format!("{} MiB", self.memory_bytes / MIB)
        }
    }
}

/// The bytes `text` names, a whole number of `Mi` or `Gi` above zero.
fn memory_bytes(text: &str) -> Option<u64> {
    let (number, unit) = match text.strip_suffix("Gi") {
        Some(number) => (number, GIB),
        None => (text.strip_suffix("Mi")?, MIB),
    };
    let bytes = number.parse::<u64>().ok()?.checked_mul(unit)?;
    (bytes > 0 && i64::try_from(bytes).is_ok()).then_some(bytes)
}

/// How many of a failed build's last lines are read for a killed program.
const LAST_LINES: usize = 40;

/// Whether the end of a failed build's output shows that a program was
/// killed, as one that passes the memory limit is. The engine names no
/// reason.
pub fn shows_a_killed_program(log: &str) -> bool {
    log.lines().rev().take(LAST_LINES).any(|line| {
        let line = line.trim_end();
        line.ends_with("Killed")
            || [
                "SIGKILL",
                "signal: 9",
                "signal: killed",
                "exit status 137",
                "exit code 137",
                "exit code: 137",
            ]
            .iter()
            .any(|sign| line.contains(sign))
    })
}

/// The names a run owns its built images under in the build host's store,
/// `localhost/aegis-run/<run>/` (D6; aegis-architecture ITEM-287).
pub fn run_image_prefix(run: uuid::Uuid) -> String {
    format!("localhost/aegis-run/{run}/")
}

/// Whether `reference` names an image only this node's store holds: a
/// content address `sha256:<hex>`, an image id or a prefix of one (12 to 64
/// lowercase hex), which an engine resolves in its own store, or a name a run
/// owns its build under. A registry reference, by tag or by digest, is not.
pub fn names_local_image(reference: &str) -> bool {
    let reference = reference.trim();
    let lower_hex =
        |s: &str| !s.is_empty() && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if let Some(id) = reference.strip_prefix("sha256:") {
        return lower_hex(id);
    }
    if (12..=64).contains(&reference.len()) && lower_hex(reference) {
        return true;
    }
    reference.starts_with("localhost/aegis-run/")
}

/// The sentence a step or service of `run` naming `reference` is refused
/// with, or `None` when it may use it (aegis-architecture ITEM-287). A run
/// uses only the unpushed images its own image.build states built: an image
/// only this node's store holds is admitted when the store's image (its
/// `tags`, `None` when the store holds none) carries the run's own name. A
/// registry image is never held to it. A build host's worker also takes
/// other runs' steps, so without this a run could name another tenant's
/// unpushed image there (CLAUSE-1003).
pub fn local_image_refusal(
    reference: &str,
    run: uuid::Uuid,
    tags: Option<&[String]>,
) -> Option<String> {
    if !names_local_image(reference) {
        return None;
    }
    let prefix = run_image_prefix(run);
    if tags.is_some_and(|tags| tags.iter().any(|tag| tag.starts_with(&prefix))) {
        return None;
    }
    Some(format!(
        "image {reference} names an image in this node's store that this run did not build: a run uses only the unpushed images its own image.build states built"
    ))
}

/// This node's image store, as [`admit_local_image`] reads it.
#[async_trait::async_trait]
pub trait LocalImages: Send + Sync {
    /// The tags of the image `reference` resolves to in this node's store;
    /// `None` when the store holds none.
    async fn tags_of(&self, reference: &str) -> Result<Option<Vec<String>>, String>;
}

/// [`local_image_refusal`] against `images`, this node's store. With no
/// store to read, an image only the store could hold is refused: it fails
/// closed.
pub async fn admit_local_image(
    images: Option<&dyn LocalImages>,
    reference: &str,
    run: uuid::Uuid,
) -> Result<(), String> {
    if !names_local_image(reference) {
        return Ok(());
    }
    let Some(images) = images else {
        return Err(format!(
            "image {reference} names an image in this node's store, and this node cannot tell which run built it"
        ));
    };
    let tags = images
        .tags_of(reference.trim())
        .await
        .map_err(|e| format!("image {reference}: this node's store could not be read: {e}"))?;
    match local_image_refusal(reference, run, tags.as_deref()) {
        None => Ok(()),
        Some(sentence) => Err(sentence),
    }
}

/// Whether `part` is a letter or a digit, then letters, digits, `.`, `_`
/// and `-`.
fn is_name_part(part: &str) -> bool {
    part.starts_with(|c: char| c.is_ascii_alphanumeric())
        && part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Whether `name` is an image's name in a registry: `[host[:port]/]path`,
/// with `:tag` after a host. A host with a port has a dot in it or is
/// `localhost`, so that no other kind of source reads as one.
fn is_registry_name(name: &str) -> bool {
    let (host, path) = match name.split_once('/') {
        Some((host, path)) => (Some(host), path),
        None => (None, name),
    };
    let hosted = match host.map(|host| host.split_once(':').unwrap_or((host, "443"))) {
        Some((host_name, port)) => {
            let ported = host.is_some_and(|host| host.contains(':'));
            is_name_part(host_name)
                && (!ported || host_name.contains('.') || host_name == "localhost")
                && !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit())
        }
        None => true,
    };
    let (path, tagged) = match path.split_once(':') {
        Some((path, tag)) => (path, host.is_some() && is_name_part(tag)),
        None => (path, true),
    };
    hosted && tagged && path.split('/').all(is_name_part)
}

/// Whether `reference` names an image by digest: a registry reference
/// ending `@sha256:<64 hex>`, or a content address on the build host,
/// `sha256:<64 hex>`, as an earlier state's output is with no binding (D6).
fn is_digest_reference(reference: &str) -> bool {
    let hex = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
    match reference.rsplit_once("@sha256:") {
        Some((name, digest)) => is_registry_name(name) && hex(digest),
        None => reference.strip_prefix("sha256:").is_some_and(hex),
    }
}

/// `text` with every `$NAME` and `${NAME}` replaced by its value in `args`;
/// `None` when one names no value.
fn substitute(text: &str, args: &HashMap<String, Option<String>>) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let (name, tail) = if let Some(braced) = after.strip_prefix('{') {
            let end = braced.find('}')?;
            (&braced[..end], &braced[end + 1..])
        } else {
            let end = after
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(after.len());
            (&after[..end], &after[end..])
        };
        if name.is_empty() {
            return None;
        }
        out.push_str(args.get(name)?.as_deref()?);
        rest = tail;
    }
    out.push_str(rest);
    Some(out)
}

/// The instructions an `image.build` state's build file is written in.
const INSTRUCTIONS: [&str; 17] = [
    "ADD",
    "ARG",
    "CMD",
    "COPY",
    "ENTRYPOINT",
    "ENV",
    "EXPOSE",
    "FROM",
    "HEALTHCHECK",
    "LABEL",
    "MAINTAINER",
    "RUN",
    "SHELL",
    "STOPSIGNAL",
    "USER",
    "VOLUME",
    "WORKDIR",
];

/// The `ARG`s the engine gives values of its own.
const PLATFORM_ARGS: [&str; 8] = [
    "BUILDARCH",
    "BUILDOS",
    "BUILDPLATFORM",
    "BUILDVARIANT",
    "TARGETARCH",
    "TARGETOS",
    "TARGETPLATFORM",
    "TARGETVARIANT",
];

/// The build file `path` is named plainly: `Ok`, or the sentence the state
/// is refused with. A plain name is letters, digits, `.`, `_`, `-` and `/`,
/// and its last part is neither `null` nor ends in `.in`.
pub fn check_build_file_name(path: &str) -> Result<(), String> {
    let plain = path
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'));
    let name = path.rsplit('/').next().unwrap_or_default();
    if plain && name != "null" && !name.to_ascii_lowercase().ends_with(".in") {
        return Ok(());
    }
    Err(format!(
        "file '{path}' is not a name an image.build state's build file may have: letters, digits, '.', '_', '-' and '/', not ending in .in and not null."
    ))
}

/// Whether `declared`, a word of an `ARG` before the first `FROM`, is a name
/// alone or a name and a value, the value bare or in one pair of double
/// quotes.
fn is_plain_arg(declared: &str) -> bool {
    let (name, value) = declared.split_once('=').unwrap_or((declared, ""));
    let value = value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or(value);
    !name.is_empty()
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !value.contains(['"', '\'', '\\'])
}

/// Whether `flag`, of a `RUN`, is a `--network`, which `check_run_networks`
/// reads, or a `--mount` of a cache at an absolute path with no other option.
fn is_plain_run_flag(flag: &str) -> bool {
    let Some(mount) = flag.strip_prefix("--mount=") else {
        return flag.starts_with("--network=");
    };
    let mut options: Vec<&str> = mount.split(',').collect();
    options.sort_unstable();
    let [target, "type=cache"] = options.as_slice() else {
        return false;
    };
    target.strip_prefix("target=/").is_some_and(|path| {
        path.split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        })
    })
}

/// Whether `name`, a stage's, is lowercase letters, digits, `.`, `_` and `-`.
fn is_plain_stage(name: &str) -> bool {
    name.chars()
        .all(|c| matches!(c, 'a'..='z' | '0'..='9' | '.' | '_' | '-'))
}

/// The build file `path`, whose text is `text`, is written in the plain form
/// the checks below read: `Ok`, or the sentence the state is refused with,
/// naming the line.
///
/// - Its only blanks are spaces, tabs and line feeds, and it has no other
///   control character and no byte order mark.
/// - A continued line has a blank before its backslash, and the next line is
///   neither empty nor a comment. The backslash is the only escape character.
/// - Every instruction is one of `INSTRUCTIONS`, with no here-document, and
///   its flags have no quote and no backslash.
/// - A `RUN` has no flag but `--network` and a `--mount` of
///   `type=cache,target=<absolute path>`.
/// - Before the first `FROM` there are only `ARG`s, each name declared once
///   and none of `PLATFORM_ARGS`.
/// - A `FROM` is an image, or an image, `AS` and a name in lowercase, after
///   its flags.
pub fn check_build_file(path: &str, text: &str) -> Result<(), String> {
    let refused = |line: usize, why: &str| Err(format!("{path}, line {line}: {why}"));
    for (index, line) in text.split('\n').enumerate() {
        let odd = |c: char| {
            c == '\u{feff}' || (c != ' ' && c != '\t' && (c.is_whitespace() || c.is_control()))
        };
        if let Some(c) = line.chars().find(|c| odd(*c)) {
            let why = format!(
                "the character U+{:04X} is not one a build file may have; its blanks are spaces and tabs, and its lines end in a line feed alone.",
                u32::from(c)
            );
            return refused(index + 1, &why);
        }
    }

    let mut continued = false;
    for (index, line) in text.lines().map(str::trim).enumerate() {
        let comment = line.strip_prefix('#');
        if continued && (line.is_empty() || comment.is_some()) {
            return refused(
                index + 1,
                "an empty line or a comment stands inside a continued instruction; put it before the instruction.",
            );
        }
        if let Some(comment) = comment {
            let directive: String = comment.split_whitespace().collect();
            let directive = directive.to_ascii_lowercase();
            if directive.starts_with("escape=") && directive != "escape=\\" {
                return refused(
                    index + 1,
                    "it sets an escape character other than a backslash, which an image.build state does not read.",
                );
            }
            continue;
        }
        let body = line.strip_suffix('\\');
        continued = body.is_some();
        if body.is_some_and(|body| !body.is_empty() && !body.ends_with([' ', '\t'])) {
            return refused(
                index + 1,
                "a continued line has a space before its backslash.",
            );
        }
    }

    let mut args: HashSet<String> = HashSet::new();
    let mut begun = false;
    for (line, instruction) in instructions(text) {
        let mut words = instruction.split_whitespace();
        let keyword = words.next().unwrap_or_default().to_ascii_uppercase();
        if !INSTRUCTIONS.contains(&keyword.as_str()) {
            let why = format!(
                "{keyword} is not an instruction an image.build state's build file may have."
            );
            return refused(line, &why);
        }
        if instruction.contains("<<") {
            return refused(
                line,
                "a here-document is not read; write the file in the build context and COPY it.",
            );
        }
        let mut flags = words.clone().take_while(|word| word.starts_with("--"));
        if let Some(flag) = flags.find(|flag| flag.contains(['"', '\'', '\\'])) {
            let why = format!("{flag} has a quote or a backslash in a flag.");
            return refused(line, &why);
        }
        match keyword.as_str() {
            "FROM" => {
                begun = true;
                let operands: Vec<&str> = words.skip_while(|w| w.starts_with("--")).collect();
                let plain = match operands.as_slice() {
                    [_] => true,
                    [_, word, name] => word.eq_ignore_ascii_case("AS") && is_plain_stage(name),
                    _ => false,
                };
                if !plain {
                    let why = format!(
                        "{instruction} is neither FROM <image> nor FROM <image> AS <name in lowercase>."
                    );
                    return refused(line, &why);
                }
            }
            "ARG" if !begun => {
                for declared in words {
                    let name = declared.split('=').next().unwrap_or_default();
                    if !is_plain_arg(declared)
                        || PLATFORM_ARGS.contains(&name)
                        || !args.insert(name.to_string())
                    {
                        let why = format!(
                            "ARG {declared} is not read: before the first FROM a name is declared once, with a value that has no blank, inner quote or backslash, and is none the engine sets."
                        );
                        return refused(line, &why);
                    }
                }
            }
            _ if !begun => {
                let why = format!("{keyword} stands before the first FROM.");
                return refused(line, &why);
            }
            "RUN" => {
                let mut flags = words.take_while(|word| word.starts_with("--"));
                if let Some(flag) = flags.find(|flag| !is_plain_run_flag(flag)) {
                    let why = format!(
                        "{flag} is not a flag an image.build state's RUN may have: --network, or --mount=type=cache,target=<absolute path>."
                    );
                    return refused(line, &why);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// The build file's instructions, each with the line it starts on: line
/// continuations joined, comments and blank lines left out.
fn instructions(text: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut current: Option<(usize, String)> = None;
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if current.is_none() && (line.is_empty() || line.starts_with('#')) {
            continue;
        }
        let (start, mut joined) = current.take().unwrap_or((index + 1, String::new()));
        let (body, continues) = match line.strip_suffix('\\') {
            Some(body) => (body.trim_end(), true),
            None => (line, false),
        };
        if !body.starts_with('#') {
            if !joined.is_empty() && !body.is_empty() {
                joined.push(' ');
            }
            joined.push_str(body);
        }
        if continues {
            current = Some((start, joined));
        } else if !joined.is_empty() {
            out.push((start, joined));
        }
    }
    if let Some((start, joined)) = current {
        if !joined.is_empty() {
            out.push((start, joined));
        }
    }
    out
}

/// The images `instruction` reads files from beside its stage's own: the
/// `--from` of a `COPY`. The engine fetches one it does not have, as it does
/// a `FROM`'s.
fn images_read(instruction: &str) -> Vec<String> {
    let mut words = instruction.split_whitespace().peekable();
    words.next_if(|word| word.eq_ignore_ascii_case("ONBUILD"));
    if !words
        .next()
        .is_some_and(|word| word.eq_ignore_ascii_case("COPY"))
    {
        return Vec::new();
    }
    let flags = words.take_while(|word| word.starts_with("--"));
    // The engine reads a flag's variables, quotes and escapes first.
    flags
        .map(|flag| flag.replace(['"', '\'', '\\'], ""))
        .filter_map(|flag| match flag.split_once('=') {
            Some(("--from", image)) => Some(image.to_string()),
            Some((name, _)) if !name.contains('$') => None,
            _ => flag.contains('$').then_some(flag),
        })
        .collect()
}

/// Every image the build file `path`, whose text is `text`, fetches is
/// pinned (D4): `Ok`, or the sentence the state is refused with, naming the
/// line. A `FROM` names an image by digest, a stage built earlier in the
/// same file, or `scratch`, and never a stage through a variable; a
/// `COPY --from` names an image by digest or an earlier stage, by name or
/// number, and never through a variable.
///
/// An `ARG` in a `FROM` is read with the value the build uses: the state's
/// `build_args`, else the `ARG`'s default. One with neither is unknown, and
/// an unknown image is not pinned. Only an `ARG` before the first `FROM`
/// has a value there.
pub fn check_pinned_from(
    path: &str,
    text: &str,
    build_args: &BTreeMap<String, String>,
) -> Result<(), String> {
    images_fetched(path, text, build_args).map(|_| ())
}

/// The images the build file `path` fetches, each with its line, once every
/// one is pinned ([`check_pinned_from`]): neither `scratch` nor a stage.
pub fn images_fetched(
    path: &str,
    text: &str,
    build_args: &BTreeMap<String, String>,
) -> Result<Vec<(usize, String)>, String> {
    let mut fetched: Vec<(usize, String)> = Vec::new();
    let mut args: HashMap<String, Option<String>> = HashMap::new();
    let mut stages: HashSet<String> = HashSet::new();
    // The stage being read, by name once it has one, and those begun so far.
    let mut current: Option<String> = None;
    let mut begun = 0usize;
    for (line, instruction) in instructions(text) {
        let mut words = instruction.split_whitespace();
        let Some(keyword) = words.next() else {
            continue;
        };
        if keyword.eq_ignore_ascii_case("ARG") {
            if begun > 0 {
                continue;
            }
            for declared in words {
                let (name, default) = match declared.split_once('=') {
                    Some((name, value)) => (name, Some(value.trim_matches('"').to_string())),
                    None => (declared, None),
                };
                let value = build_args.get(name).cloned().or(default);
                args.insert(name.to_string(), value);
            }
            continue;
        }
        if !keyword.eq_ignore_ascii_case("FROM") {
            for image in images_read(&instruction) {
                let earlier = match image.parse::<usize>() {
                    Ok(number) => number + 1 < begun,
                    Err(_) => stages.contains(&image.to_ascii_lowercase()),
                };
                if earlier {
                    continue;
                }
                if !is_digest_reference(&image) {
                    return Err(format!(
                        "{path}, line {line}: {instruction} reads files from {image}, which is neither an image by digest nor a stage built earlier in the file, so the build would fetch a moving reference."
                    ));
                }
                fetched.push((line, image));
            }
            continue;
        }
        stages.extend(current.take());
        begun += 1;
        let refused = || {
            format!(
                "{path}, line {line}: {instruction} names neither an image by digest, a stage built earlier in the file nor scratch, so the build would fetch a moving reference."
            )
        };
        let operands: Vec<&str> = words.skip_while(|w| w.starts_with("--")).collect();
        let image = operands.first().copied().ok_or_else(refused)?;
        let resolved = substitute(image, &args).ok_or_else(refused)?;
        let fetches = !resolved.eq_ignore_ascii_case("scratch")
            && (image.contains('$') || !stages.contains(&resolved.to_ascii_lowercase()));
        if fetches {
            if !is_digest_reference(&resolved) {
                return Err(refused());
            }
            fetched.push((line, resolved));
        }
        if let [_, keyword, name] = operands.as_slice() {
            if keyword.eq_ignore_ascii_case("AS") {
                current = Some(name.to_ascii_lowercase());
            }
        }
    }
    Ok(fetched)
}

/// No `RUN` of the build file `path`, whose text is `text`, leaves the
/// network its build is given (D5): `Ok`, or the sentence the state is
/// refused with, naming the line.
///
/// `RUN --network=host` runs on the engine host's own network whatever the
/// build was given, past the state's policy. The engine expands variables
/// and strips quotes in a flag, so a flag is admitted only as it is written:
/// `--network=none` and `--network=default` alone, and any other flag by a
/// plain name. A file that sets another escape character is refused, since
/// its continued lines would be read otherwise than the engine reads them.
pub fn check_run_networks(path: &str, text: &str) -> Result<(), String> {
    let directives = text
        .lines()
        .map(str::trim)
        .take_while(|line| line.starts_with('#'));
    for (index, line) in directives.enumerate() {
        let directive: String = line[1..].split_whitespace().collect();
        let escape = directive.to_ascii_lowercase();
        if escape.starts_with("escape=") && escape != "escape=\\" {
            return Err(format!(
                "{path}, line {}: {line} sets an escape character other than a backslash, which an image.build state does not read.",
                index + 1
            ));
        }
    }
    for (line, instruction) in instructions(text) {
        let mut words = instruction.split_whitespace().peekable();
        words.next_if(|word| word.eq_ignore_ascii_case("ONBUILD"));
        if !words
            .next()
            .is_some_and(|word| word.eq_ignore_ascii_case("RUN"))
        {
            continue;
        }
        for flag in words.take_while(|word| word.starts_with("--")) {
            let (name, value) = match flag.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (flag, None),
            };
            let plain = name.chars().all(|c| c.is_ascii_lowercase() || c == '-');
            let admitted = match name {
                "--network" => matches!(value, Some("none" | "default")),
                _ => plain,
            };
            if !admitted {
                return Err(format!(
                    "{path}, line {line}: {flag} is not a network an image.build state's RUN may name: it has the network its state declares, or --network=none."
                ));
            }
        }
    }
    Ok(())
}

/// What the source of an `ADD` that the engine fetches begins with.
const REMOTE_SOURCES: [&str; 5] = ["http://", "https://", "git://", "git@", "ssh://"];

/// Whether `source`, a source of an `ADD`, is one the engine fetches, or may
/// be once its variables are read: `$URL` names anything, `dist/$NAME` only
/// a file of the context.
fn may_be_remote(source: &str) -> bool {
    let source: String = source
        .chars()
        .filter(|c| !matches!(c, '"' | '\'' | '\\'))
        .collect::<String>()
        .to_ascii_lowercase();
    let known = source.split('$').next().unwrap_or_default();
    REMOTE_SOURCES.iter().any(|remote| {
        source.starts_with(remote) || (known.len() < source.len() && remote.starts_with(known))
    })
}

/// No `ADD` of the build file `path`, whose text is `text`, names a source
/// the engine fetches (AEGIS ADR-174 D5, Update of 2026-12-23): `Ok`, or the
/// sentence the state is refused with, naming the line.
///
/// A remote file is fetched in a `RUN`, under the `network` the state
/// declares.
pub fn check_remote_add(path: &str, text: &str) -> Result<(), String> {
    for (line, instruction) in instructions(text) {
        let mut words = instruction.split_whitespace().peekable();
        words.next_if(|word| word.eq_ignore_ascii_case("ONBUILD"));
        if !words
            .next()
            .is_some_and(|word| word.eq_ignore_ascii_case("ADD"))
        {
            continue;
        }
        let operands: Vec<&str> = words.skip_while(|word| word.starts_with("--")).collect();
        let written = operands.join(" ");
        let mut operands = match serde_json::from_str::<Vec<String>>(&written) {
            Ok(operands) => operands,
            Err(_) if written.starts_with('[') => {
                return Err(format!(
                    "{path}, line {line}: ADD {written} is not a list of strings in JSON."
                ));
            }
            Err(_) => operands.iter().map(|word| word.to_string()).collect(),
        };
        // The last operand is where the sources are put.
        operands.pop();
        if let Some(source) = operands.iter().find(|source| may_be_remote(source)) {
            return Err(format!(
                "{path}, line {line}: ADD {source} names a remote source; fetch it in a RUN and check its sha256 there, or COPY it from the build context."
            ));
        }
    }
    Ok(())
}

/// The image a build made, as `<STATE>.output.image` names it (D6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildOutput {
    /// No publish binding: kept in the build host's store, by its content
    /// address.
    Local {
        /// The image's id, with or without its `sha256:` prefix.
        image_id: String,
    },
    /// Pushed under the run's publish binding.
    Pushed {
        /// The binding's registry.
        registry: String,
        /// The state's `destination`, a repository in that registry.
        destination: String,
        /// The pushed manifest's digest, with or without its `sha256:` prefix.
        digest: String,
    },
}

impl BuildOutput {
    /// `sha256:<id>`, or `<registry>/<destination>@sha256:<digest>`.
    pub fn reference(&self) -> String {
        let prefixed = |id: &str| {
            if id.starts_with("sha256:") {
                id.to_string()
            } else {
                format!("sha256:{id}")
            }
        };
        match self {
            Self::Local { image_id } => prefixed(image_id),
            Self::Pushed {
                registry,
                destination,
                digest,
            } => format!(
                "{}/{}@{}",
                registry.trim_end_matches('/'),
                destination.trim_matches('/'),
                prefixed(digest)
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::node_config::ImageBuildsConfig;
    use crate::domain::shared_kernel::TenantId;
    use std::collections::BTreeMap;

    const DIGEST: &str = "8f1f5a6a3b0d9e2c4b7a1e0f9d8c7b6a5f4e3d2c1b0a9f8e7d6c5b4a3f2e1d0c";

    fn tenant(slug: &str) -> TenantId {
        TenantId::new(slug).expect("a valid tenant slug")
    }

    fn host(slug: &str) -> ImageBuildsConfig {
        ImageBuildsConfig {
            tenant: slug.to_string(),
            ..Default::default()
        }
    }

    fn no_args() -> BTreeMap<String, String> {
        BTreeMap::new()
    }

    #[test]
    fn a_node_that_is_no_build_host_refuses_before_any_work_naming_the_node_and_the_rule() {
        let refusal = admit_build("node-7", None, EngineMode::Rootless, &tenant("acme"))
            .expect_err("a node with no spec.image_builds is no build host");
        assert!(refusal.contains("node-7"), "{refusal}");
        assert!(refusal.contains("spec.image_builds"), "{refusal}");
    }

    #[test]
    fn a_rootful_engine_refuses_before_any_work_naming_the_node_and_the_rule() {
        let refusal = admit_build(
            "node-7",
            Some(&host("acme")),
            EngineMode::Rootful,
            &tenant("acme"),
        )
        .expect_err("a rootful engine never builds");
        assert!(refusal.contains("node-7"), "{refusal}");
        assert!(refusal.contains("rootless"), "{refusal}");
    }

    #[test]
    fn a_build_host_serves_the_one_tenant_its_configuration_names() {
        assert_eq!(
            admit_build(
                "node-7",
                Some(&host("acme")),
                EngineMode::Rootless,
                &tenant("acme")
            ),
            Ok(())
        );
        let refusal = admit_build(
            "node-7",
            Some(&host("acme")),
            EngineMode::Rootless,
            &tenant("globex"),
        )
        .expect_err("another tenant's build is refused there");
        assert!(refusal.contains("node-7"), "{refusal}");
        assert!(refusal.contains("acme"), "{refusal}");
        assert!(refusal.contains("globex"), "{refusal}");
    }

    #[test]
    fn every_from_naming_a_digest_an_earlier_stage_or_scratch_is_admitted() {
        let file = format!(
            "# syntax note\n\
             FROM registry.example/node@sha256:{DIGEST} AS base\n\
             RUN echo one\n\
             FROM --platform=linux/amd64 base AS build\n\
             FROM \\\n  registry.example/debian@sha256:{DIGEST} AS app\n\
             FROM app AS smoke\n\
             FROM scratch\n"
        );
        assert_eq!(check_pinned_from("Dockerfile", &file, &no_args()), Ok(()));
    }

    #[test]
    fn a_from_naming_a_tag_is_refused_with_its_line() {
        let file =
            "# a layer over the app\n\nFROM localhost/nuclear-notes/app:cf-current\nRUN true\n";
        let refusal = check_pinned_from("deployment/app/Dockerfile", file, &no_args())
            .expect_err("a tag is a moving reference");
        assert!(refusal.contains("deployment/app/Dockerfile"), "{refusal}");
        assert!(refusal.contains("line 3"), "{refusal}");
        assert!(
            refusal.contains("FROM localhost/nuclear-notes/app:cf-current"),
            "{refusal}"
        );
    }

    #[test]
    fn a_run_mounts_a_cache_at_an_absolute_path_and_nothing_else() {
        for (mount, admitted) in [
            ("type=cache,target=/root/.cache/pip", true),
            ("target=/c,type=cache", true),
            ("type=cache", false),
            ("type=cache,target=c", false),
            ("type=cache,target=/", false),
            ("type=cache,target=/c/../d", false),
            ("type=cache,target=/$C", false),
            ("type=cache,target=/c,id=c", false),
            ("type=cache,target=/c,from=uv", false),
            ("type=cache,type=bind,target=/c", false),
            ("type=tmpfs,target=/t", false),
            ("type=bind,from=uv:latest,target=/uv", false),
            ("${UV}", false),
            ("", false),
        ] {
            let file = format!("FROM scratch\nRUN --network=none --mount={mount} true\n");
            let checked = check_build_file("Dockerfile", &file);
            assert_eq!(checked.is_ok(), admitted, "{mount}: {checked:?}");
            if let Err(refusal) = checked {
                assert!(refusal.contains("line 2"), "{mount}: {refusal}");
            }
        }
    }

    #[test]
    fn an_image_by_digest_is_named_as_a_registry_names_it() {
        for (name, admitted) in [
            ("alpine", true),
            ("library/alpine", true),
            ("registry.example/a/b:1.2-slim", true),
            ("registry.example:5000/a", true),
            ("localhost:5000/a", true),
            ("a:1", false),
            ("a:5000/b", false),
            ("a:b/c", false),
            ("a:/b", false),
            ("/a", false),
            ("./a", false),
            ("registry.example//a", false),
            ("", false),
        ] {
            let file = format!("FROM {name}@sha256:{DIGEST}\n");
            let checked = check_pinned_from("Dockerfile", &file, &no_args());
            assert_eq!(checked.is_ok(), admitted, "{name}: {checked:?}");
        }
    }

    #[test]
    fn an_image_a_copy_names_by_tag_is_refused_with_its_line() {
        for instruction in [
            "COPY --from=registry.example/uv:latest /uv /bin/uv",
            "copy --chown=1:1 --from=registry.example/uv:latest /uv /bin/uv",
            "COPY --from=registry.example/uv@sha256:abc /uv /bin/uv",
            "COPY \\\n  --from=uv:latest /uv /bin/uv",
            "ONBUILD COPY --from=uv:latest /uv /bin/uv",
            // Neither a later stage, this one, nor one there is not.
            "COPY --from=later /x /x",
            "COPY --from=app /x /x",
            "COPY --from=1 /x /x",
            // A variable may be set where this check does not read it.
            "COPY --from=$UV /uv /bin/uv",
            "COPY --fr${X}=uv:latest /uv /bin/uv",
        ] {
            let file = format!(
                "FROM scratch AS base\nFROM scratch AS app\n{instruction}\nFROM scratch AS later\n"
            );
            let refusal = check_pinned_from("deploy/Dockerfile", &file, &no_args())
                .expect_err("the build would fetch a moving reference");
            assert!(
                refusal.contains("deploy/Dockerfile, line 3"),
                "{instruction}: {refusal}"
            );
        }
    }

    #[test]
    fn a_copy_from_a_digest_or_an_earlier_stage_is_admitted() {
        let file = format!(
            "FROM scratch AS Base\n\
             FROM scratch\n\
             FROM scratch AS app\n\
             COPY --from=base /x /x\n\
             COPY --chown=1:1 --from=1 /x /x\n\
             COPY --from=registry.example/uv@sha256:{DIGEST} /uv /bin/uv\n\
             COPY from=x.txt /x\n"
        );
        assert_eq!(check_pinned_from("Dockerfile", &file, &no_args()), Ok(()));
    }

    #[test]
    fn a_from_naming_a_stage_not_yet_built_is_refused() {
        let file = format!("FROM later\nFROM registry.example/x@sha256:{DIGEST} AS later\n");
        let refusal = check_pinned_from("Dockerfile", &file, &no_args())
            .expect_err("a stage is earlier only once it is built");
        assert!(refusal.contains("line 1"), "{refusal}");
    }

    #[test]
    fn a_from_through_an_arg_is_checked_with_the_value_the_build_uses() {
        let file = format!("ARG BASE=registry.example/x@sha256:{DIGEST}\nFROM ${{BASE}}\n");
        assert_eq!(check_pinned_from("Dockerfile", &file, &no_args()), Ok(()));

        // An earlier state's output on the build host, passed as a build arg.
        let mut args = BTreeMap::new();
        args.insert("BASE".to_string(), format!("sha256:{DIGEST}"));
        let file = "ARG BASE=localhost/app:latest\nFROM $BASE AS layer\n";
        assert_eq!(check_pinned_from("Dockerfile", file, &args), Ok(()));

        // The default is a tag and no build arg replaces it.
        let refusal = check_pinned_from("Dockerfile", file, &no_args())
            .expect_err("the build would pull a tag");
        assert!(refusal.contains("line 2"), "{refusal}");

        // An arg with no value leaves the image unknown.
        let refusal = check_pinned_from("Dockerfile", "ARG BASE\nFROM ${BASE}\n", &no_args())
            .expect_err("an unknown image is not pinned");
        assert!(refusal.contains("line 2"), "{refusal}");
    }

    #[test]
    fn an_arg_of_a_stage_gives_a_later_from_no_value() {
        let file = format!(
            "ARG BASE=localhost/app:latest\nFROM scratch\nARG BASE=registry.example/x@sha256:{DIGEST}\nFROM ${{BASE}}\n"
        );
        let refusal = check_pinned_from("Dockerfile", &file, &no_args())
            .expect_err("the value is the one declared before the first FROM");
        assert!(refusal.contains("line 4"), "{refusal}");
    }

    #[test]
    fn an_add_whose_list_is_not_json_is_refused_with_its_line() {
        let file = "FROM scratch\nADD [\"\\ud800\", \"/x\"]\n";
        let refusal =
            check_remote_add("Dockerfile", file).expect_err("the list is no JSON the check reads");
        assert!(refusal.contains("line 2"), "{refusal}");
    }

    /// The images this repository publishes are written in the form an
    /// `image.build` state reads.
    #[test]
    fn the_repositorys_own_build_files_are_written_plainly() {
        for text in [
            include_str!("../../../../docker/Dockerfile"),
            include_str!("../../../../docker/Dockerfile.builder"),
            include_str!("../../../../docker/Dockerfile.document-renderer"),
            include_str!("../../../../docker/Dockerfile.git"),
            include_str!("../../../../docker/Dockerfile.model-whisper"),
            include_str!("../../../../docker/Dockerfile.pgbouncer"),
            include_str!("../../../../docker/Dockerfile.runtime"),
            include_str!("../../../../docker/Dockerfile.runtime-slim"),
        ] {
            assert_eq!(check_build_file("Dockerfile", text), Ok(()));
        }
    }

    #[test]
    fn an_add_the_engine_would_fetch_is_refused_with_its_line() {
        for add in [
            "ADD https://example.org/tool.tar.gz /tmp/",
            "add http://example.org/tool.tar.gz /tmp/",
            "ADD --checksum=sha256:abc --chown=1:1 https://example.org/x /tmp/x",
            "ADD https://github.com/acme/tool.git#v1 /src",
            "ADD git@github.com:acme/tool.git /src",
            "ADD local.txt https://example.org/x /tmp/",
            "ADD [\"https://example.org/a b\", \"/tmp/x\"]",
            "ADD \"https://example.org/x\" /tmp/x",
            "ADD \\\n  https://example.org/x /tmp/x",
            "ONBUILD ADD https://example.org/x /tmp/x",
            // A variable the engine reads may name any of these.
            "ADD ${MODEL_URL} /tmp/model.bin",
            "ADD http${S}://example.org/x /tmp/x",
        ] {
            let file = format!("FROM scratch\n{add}\n");
            let refusal = check_remote_add("deploy/Dockerfile", &file)
                .expect_err("a remote source is refused");
            assert!(
                refusal.contains("deploy/Dockerfile, line 2"),
                "{add}: {refusal}"
            );
            assert!(refusal.contains("RUN"), "{add}: {refusal}");
        }
    }

    #[test]
    fn an_add_from_the_build_context_is_admitted() {
        let file = "FROM scratch\n\
                    ADD app.tar.gz /app\n\
                    ADD --chown=1:1 dist/${VERSION}.tar app-$VERSION.tar /app/\n\
                    ADD app.txt $HOME\n\
                    ADD [\"a b.txt\", \"/app/\"]\n\
                    COPY app.txt /app/\n\
                    RUN curl -fsSLo /tmp/x https://example.org/x\n";
        assert_eq!(check_remote_add("Dockerfile", file), Ok(()));
    }

    /// The images this repository publishes are built as `image.build` states
    /// too, so each fetches inside a `RUN`, checked by its sha256.
    #[test]
    fn the_repositorys_own_images_fetch_nothing_through_an_add() {
        for (path, text) in [
            (
                "docker/Dockerfile.document-renderer",
                include_str!("../../../../docker/Dockerfile.document-renderer"),
            ),
            (
                "docker/Dockerfile.model-whisper",
                include_str!("../../../../docker/Dockerfile.model-whisper"),
            ),
        ] {
            assert_eq!(check_remote_add(path, text), Ok(()));
            assert_eq!(text.matches("| sha256sum -c -").count(), 2, "{path}");
        }
    }

    #[test]
    fn a_digest_must_be_a_whole_sha256() {
        let file = "FROM registry.example/x@sha256:abc\n";
        assert!(check_pinned_from("Dockerfile", file, &no_args()).is_err());
        let file = "FROM sha256:abc\n";
        assert!(check_pinned_from("Dockerfile", file, &no_args()).is_err());
    }

    #[test]
    fn a_run_that_names_the_hosts_network_is_refused_with_its_line() {
        for run in [
            "RUN --network=host curl -fsS https://example.org",
            "run --mount=type=cache,target=/x --network=host true",
            "RUN \\\n  --network=host true",
            "ONBUILD RUN --network=host true",
            "RUN --network=$NET true",
            "RUN --network=\"host\" true",
            "RUN --net${X}=host true",
            "RUN --network true",
        ] {
            let file = format!("FROM scratch\n{run}\n");
            let refusal = check_run_networks("deploy/Dockerfile", &file)
                .expect_err("a RUN has the build's network or none");
            assert!(
                refusal.contains("deploy/Dockerfile, line 2"),
                "{run}: {refusal}"
            );
        }
        // Another escape character would hide a flag on a continued line.
        let file = "# escape=`\nFROM scratch\nRUN `\n --network=host true\n";
        let refusal = check_run_networks("Dockerfile", file)
            .expect_err("the file is read with a backslash as its escape");
        assert!(refusal.contains("escape"), "{refusal}");
    }

    #[test]
    fn a_run_on_the_builds_own_network_or_none_is_admitted() {
        let file = "# escape=\\\nFROM scratch\n\
                    RUN true\n\
                    RUN --network=none true\n\
                    RUN --network=default true\n\
                    RUN --mount=type=cache,target=/x make\n\
                    RUN podman run --network=host x\n";
        assert_eq!(check_run_networks("Dockerfile", file), Ok(()));
    }

    #[test]
    fn the_output_is_the_content_address_on_the_host_or_the_pushed_reference_by_digest() {
        let local = BuildOutput::Local {
            image_id: DIGEST.to_string(),
        };
        assert_eq!(local.reference(), format!("sha256:{DIGEST}"));
        let local = BuildOutput::Local {
            image_id: format!("sha256:{DIGEST}"),
        };
        assert_eq!(local.reference(), format!("sha256:{DIGEST}"));
        let pushed = BuildOutput::Pushed {
            registry: "registry.example".to_string(),
            destination: "nuclear-notes/app".to_string(),
            digest: format!("sha256:{DIGEST}"),
        };
        assert_eq!(
            pushed.reference(),
            format!("registry.example/nuclear-notes/app@sha256:{DIGEST}")
        );
    }

    #[test]
    fn spec_image_builds_needs_its_tenant_only_and_refuses_a_key_it_does_not_know() {
        let parsed: ImageBuildsConfig =
            serde_yaml::from_str("tenant: acme\n").expect("the tenant is enough");
        assert_eq!(parsed, host("acme"));
        assert!(serde_yaml::from_str::<ImageBuildsConfig>("tenant: acme\nshared: true\n").is_err());
    }

    /// ADR-174 D7, Update of 2026-12-24 (second): the build host says how
    /// much a build may use, never the pipeline.
    #[test]
    fn spec_image_builds_sets_the_most_a_build_may_use() {
        let parsed =
            serde_yaml::from_str::<ImageBuildsConfig>("tenant: acme\nmemory: 3Gi\ncpu: 1500\n");
        assert!(parsed.is_ok(), "{parsed:?}");
        assert_eq!(
            BuildLimits::of("node-7", &parsed.unwrap()),
            Ok(BuildLimits {
                memory_bytes: 3 * GIB,
                cpu_millis: 1_500
            })
        );
    }

    #[test]
    fn a_build_host_that_names_no_limit_gives_a_build_two_gibibytes_and_one_cpu() {
        let limits = BuildLimits::of("node-7", &host("acme")).unwrap();
        assert_eq!((limits.memory_bytes, limits.cpu_millis), (2 * GIB, 1_000));
        assert_eq!(limits.memory(), "2 GiB");
        let odd = ImageBuildsConfig {
            memory: Some("1536Mi".to_string()),
            ..host("acme")
        };
        assert_eq!(
            BuildLimits::of("node-7", &odd).unwrap().memory(),
            "1536 MiB"
        );
    }

    #[test]
    fn a_limit_that_cannot_be_read_is_refused_and_never_means_no_limit() {
        for memory in ["", "0Gi", "2", "2GB", "-1Gi", "1.5Gi", "99999999999Gi"] {
            let config = ImageBuildsConfig {
                memory: Some(memory.to_string()),
                ..host("acme")
            };
            let refusal = BuildLimits::of("node-7", &config).expect_err(memory);
            assert!(refusal.contains("node-7"), "{refusal}");
            assert!(refusal.contains("spec.image_builds.memory"), "{refusal}");
        }
        let config = ImageBuildsConfig {
            cpu: Some(0),
            ..host("acme")
        };
        let refusal = BuildLimits::of("node-7", &config).expect_err("no CPU");
        assert!(refusal.contains("spec.image_builds.cpu"), "{refusal}");
    }

    #[test]
    fn a_killed_program_is_seen_only_at_the_end_of_a_builds_output() {
        assert!(shows_a_killed_program("make: *** [all] Error 1\nKilled\n"));
        assert!(!shows_a_killed_program("error: exit status 1\n"));
        let long_ago = format!("Killed\n{}", "compiling\n".repeat(LAST_LINES));
        assert!(!shows_a_killed_program(&long_ago));
    }
}
