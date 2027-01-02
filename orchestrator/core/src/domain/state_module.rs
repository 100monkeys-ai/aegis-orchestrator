// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Host state modules (AEGIS ADR-157, Update `modules-2026-12-25`): a named,
//! versioned group of resources with typed inputs, and its expansion into
//! ordinary resources before anything is sent to a host.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The digest of a published module's text, lowercase hex.
pub use crate::domain::host_state::manifest_sha256 as module_sha256;
use crate::domain::host_state::RESOURCE_KINDS;
use crate::domain::text_pattern;

/// How deep modules may use one another.
pub const MAX_DEPTH: usize = 5;
/// The most resources a state that uses modules may become, for one host.
pub const MAX_RESOURCES: usize = 500;
/// The most bytes it may become, for one host.
pub const MAX_BYTES: usize = 1024 * 1024;
/// The most different modules one host's expansion reads.
pub const MAX_MODULES: usize = 32;
/// The most inputs a module takes.
pub const MAX_INPUTS: usize = 64;
/// The most an input's pattern may compile to: each one is kept until the
/// expansion is done.
const MAX_PATTERN_BYTES: usize = 128 * 1024;
const MAX_MANIFEST_BYTES: usize = 256 * 1024;
const MAX_INPUT_BYTES: usize = 64 * 1024;

/// The kind of a resource that uses a module.
pub const MODULE_KIND: &str = "module";

const TOO_BIG: &str = "the modules of this state become more than 1 MiB";
const LIST_OF_WORDS: &str =
    "a command that uses an input must be a list of words, not a shell line";

/// Programs that run text they are given, or start the program they are given.
/// An input is never a word of theirs. No such list is complete: what a person
/// approves is every command as it will run.
const RUNS_TEXT: &[&str] = &[
    "sh",
    "bash",
    "rbash",
    "dash",
    "ash",
    "ksh",
    "mksh",
    "zsh",
    "fish",
    "csh",
    "tcsh",
    "python",
    "pypy",
    "perl",
    "ruby",
    "node",
    "nodejs",
    "deno",
    "bun",
    "php",
    "lua",
    "awk",
    "gawk",
    "mawk",
    "sed",
    "tclsh",
    "expect",
    "pwsh",
    "su",
    "sudo",
    "doas",
    "runuser",
    "ssh",
    "eval",
    "xargs",
    "parallel",
    "busybox",
    "env",
    "timeout",
    "nice",
    "ionice",
    "nohup",
    "setsid",
    "stdbuf",
    "taskset",
    "time",
    "watch",
    "flock",
    "strace",
    "chroot",
    "nsenter",
    "unshare",
    "systemd-run",
    "find",
    "psql",
    "mysql",
    "mariadb",
    "sqlite3",
];

/// Programs that start another only with one of [`STARTS`] among their words.
const ENGINES: &[&str] = &["podman", "docker", "nerdctl", "crictl", "kubectl"];
const STARTS: &[&str] = &["exec", "run", "create"];

/// Long options that take a program or its text, whatever program has them.
const TAKES_PROGRAM: &[&str] = &[
    "--command",
    "--eval",
    "--exec",
    "--execute",
    "--expression",
    "-exec",
    "-execdir",
    "-ok",
    "-okdir",
];

/// The patterns of a module's inputs, compiled, by the input's name.
type Patterns = BTreeMap<String, Regex>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ModuleManifest {
    #[serde(rename = "apiVersion")]
    pub api_version: String,
    pub kind: String,
    pub metadata: ModuleMetadata,
    pub spec: ModuleSpec,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ModuleMetadata {
    pub name: String,
    /// The author's SemVer version. A published version never changes.
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ModuleSpec {
    /// The inputs, in the form agents and workflows declare theirs (ADR-092).
    /// A resource names one as `((inputs.NAME))`.
    #[serde(default)]
    pub input_schema: InputSchema,
    /// The secrets the module asks for, by its own names. A state hands each
    /// over by name; a resource names one as `((secret.NAME))`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<String>,
    /// What others may name as `((outputs.ID.NAME))`, ID the use's id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub outputs: BTreeMap<String, ModuleOutput>,
    pub resources: Vec<Value>,
}

/// Exactly one of a text made from inputs, and a resource others may watch.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ModuleOutput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SchemaType {
    #[default]
    Object,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct InputSchema {
    #[serde(rename = "type")]
    pub schema_type: SchemaType,
    #[serde(default)]
    pub properties: BTreeMap<String, InputProperty>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required: Vec<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum InputType {
    String,
    Integer,
    Number,
    Boolean,
    Array,
}

impl InputType {
    fn words(self) -> &'static str {
        match self {
            Self::String => "a string",
            Self::Integer => "an integer",
            Self::Number => "a number",
            Self::Boolean => "true or false",
            Self::Array => "a list",
        }
    }

    fn holds(self, v: &Value) -> bool {
        match self {
            Self::String => v.is_string(),
            Self::Integer => v.is_i64() || v.is_u64(),
            Self::Number => v.is_number(),
            Self::Boolean => v.is_boolean(),
            Self::Array => v.is_array(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct InputProperty {
    #[serde(rename = "type")]
    pub input_type: InputType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    #[serde(default, rename = "enum", skip_serializing_if = "Vec::is_empty")]
    pub one_of: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimum: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maximum: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<InputItems>,
    /// The text may have several lines. Without it an input is one line: a
    /// second line of a unit file can be a second command.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub multiline: bool,
}

/// What each entry of a list input is.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct InputItems {
    #[serde(rename = "type")]
    pub input_type: InputType,
}

impl InputSchema {
    /// Each input's pattern, compiled once, and what is wrong with them.
    fn patterns(&self) -> (Patterns, Vec<String>) {
        let mut patterns = Patterns::new();
        if self.properties.len() > MAX_INPUTS {
            let why = format!("spec.input_schema: a module takes at most {MAX_INPUTS} inputs");
            return (patterns, vec![why]);
        }
        let mut problems = Vec::new();
        for (name, property) in &self.properties {
            let Some(pattern) = &property.pattern else {
                continue;
            };
            match text_pattern::compile_within(pattern, MAX_PATTERN_BYTES) {
                Ok(compiled) => {
                    patterns.insert(name.clone(), compiled);
                }
                Err(why) => problems.push(format!(
                    "spec.input_schema.properties.{name}: pattern is refused: {why}"
                )),
            }
        }
        (patterns, problems)
    }
}

impl InputProperty {
    /// `value` as this input takes it, or why it does not. `pattern` is the
    /// input's own, compiled.
    fn accept(&self, name: &str, value: &Value, pattern: Option<&Regex>) -> Result<Value, String> {
        let value = self.read_as_type(value);
        if !self.input_type.holds(&value) {
            return Err(format!(
                "the input {name} must be {}",
                self.input_type.words()
            ));
        }
        match &value {
            Value::String(s) => self.check_text(name, s, pattern)?,
            Value::Array(items) => {
                if items.len() > MAX_RESOURCES {
                    return Err(format!(
                        "the input {name} has more than {MAX_RESOURCES} entries"
                    ));
                }
                for item in items {
                    match (item, &self.items) {
                        (item, Some(of)) if !of.input_type.holds(item) => {
                            return Err(format!(
                                "each entry of the input {name} must be {}",
                                of.input_type.words()
                            ));
                        }
                        (Value::String(s), _) => self.check_text(name, s, pattern)?,
                        (Value::Number(_) | Value::Bool(_), _) => {}
                        _ => {
                            return Err(format!(
                                "an entry of the input {name} is a string, a number, or true or false"
                            ));
                        }
                    }
                }
            }
            _ => {}
        }
        if let Some(n) = value.as_f64() {
            if let Some(least) = self.minimum.filter(|least| n < *least) {
                return Err(format!("the input {name} must be at least {least}"));
            }
            if let Some(most) = self.maximum.filter(|most| n > *most) {
                return Err(format!("the input {name} must be at most {most}"));
            }
        }
        if !self.one_of.is_empty() && !self.one_of.contains(&value) {
            return Err(format!(
                "the input {name} must be one of {}",
                Value::Array(self.one_of.clone())
            ));
        }
        Ok(value)
    }

    /// A state's `vars` are strings, so "8080" is read as the number that the
    /// schema asks for.
    fn read_as_type(&self, value: &Value) -> Value {
        let Value::String(s) = value else {
            return value.clone();
        };
        match self.input_type {
            InputType::Integer => s.parse::<i64>().ok().map(Value::from),
            InputType::Number => s.parse::<f64>().ok().map(Value::from),
            InputType::Boolean => s.parse::<bool>().ok().map(Value::from),
            InputType::String | InputType::Array => None,
        }
        .unwrap_or_else(|| value.clone())
    }

    fn check_text(&self, name: &str, s: &str, pattern: Option<&Regex>) -> Result<(), String> {
        if s.len() > MAX_INPUT_BYTES {
            return Err(format!("the input {name} is longer than 64 KiB"));
        }
        if s.contains("((") {
            return Err(format!(
                "the input {name} holds \"((\": an input is a value and opens no placeholder"
            ));
        }
        let ends_a_line = |c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}');
        if self.multiline {
            if s.chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
            {
                return Err(format!("the input {name} holds a control character"));
            }
        } else if s.chars().any(ends_a_line) {
            return Err(format!(
                "the input {name} must be one line without control characters: its schema does not say multiline"
            ));
        }
        if let Some(pattern) = pattern.filter(|pattern| !pattern.is_match(s)) {
            return Err(format!("the input {name} does not match {pattern}"));
        }
        Ok(())
    }

    fn problems(&self, name: &str, required: bool, pattern: Option<&Regex>, p: &mut Vec<String>) {
        let at = format!("spec.input_schema.properties.{name}");
        if !ident_ok(name) {
            p.push(format!(
                "{at}: a name is letters, digits and '_', not starting with a digit"
            ));
        }
        if self.multiline && !matches!(self.input_type, InputType::String | InputType::Array) {
            p.push(format!("{at}: only text can be multiline"));
        }
        match &self.default {
            Some(value) => {
                if let Err(why) = self.accept(name, value, pattern) {
                    p.push(format!("{at}: the default is refused: {why}"));
                }
            }
            None if !required => {
                p.push(format!("{at} needs a default, or to be listed in required"));
            }
            None => {}
        }
    }
}

impl ModuleManifest {
    /// Read and check a module's text, with every problem found.
    pub fn parse(yaml: &str) -> Result<Self, Vec<String>> {
        Self::read(yaml).map(|(manifest, _)| manifest)
    }

    /// [`Self::parse`], with the patterns of its inputs.
    fn read(yaml: &str) -> Result<(Self, Patterns), Vec<String>> {
        if yaml.len() > MAX_MANIFEST_BYTES {
            return Err(vec!["a module's text is at most 256 KiB".into()]);
        }
        let manifest: Self = serde_yaml::from_str(yaml).map_err(|e| vec![e.to_string()])?;
        let (patterns, mut problems) = manifest.spec.input_schema.patterns();
        problems.extend(manifest.problems(&patterns));
        if problems.is_empty() {
            Ok((manifest, patterns))
        } else {
            Err(problems)
        }
    }

    fn problems(&self, patterns: &Patterns) -> Vec<String> {
        let mut p = Vec::new();
        if self.api_version != "100monkeys.ai/v1" {
            p.push(format!(
                "apiVersion must be 100monkeys.ai/v1, not {:?}",
                self.api_version
            ));
        }
        if self.kind != "HostStateModule" {
            p.push(format!("kind must be HostStateModule, not {:?}", self.kind));
        }
        if !name_ok(&self.metadata.name) {
            p.push(format!(
                "metadata.name {:?} must be 1-63 lowercase letters, digits, '-' or '.', starting with a letter or digit",
                self.metadata.name
            ));
        }
        if !exact_version(&self.metadata.version) {
            p.push(format!(
                "metadata.version {:?} must be an exact version, such as 1.2.0",
                self.metadata.version
            ));
        }
        let schema = &self.spec.input_schema;
        for (name, property) in &schema.properties {
            let required = schema.required.contains(name);
            property.problems(name, required, patterns.get(name), &mut p);
        }
        for name in &schema.required {
            if !schema.properties.contains_key(name) {
                p.push(format!(
                    "spec.input_schema.required names {name}, which properties does not declare"
                ));
            }
        }
        for name in &self.spec.secrets {
            if !ident_ok(name) {
                p.push(format!(
                    "spec.secrets: {name:?} must be letters, digits and '_', not starting with a digit"
                ));
            }
        }
        self.resource_problems(&mut p);
        self.output_problems(&mut p);
        p
    }

    fn resource_problems(&self, p: &mut Vec<String>) {
        if self.spec.resources.is_empty() {
            p.push("spec.resources must name at least one resource".into());
        }
        let mut ids = BTreeSet::new();
        for (i, r) in self.spec.resources.iter().enumerate() {
            let at = format!("spec.resources[{i}]");
            if !r.is_object() {
                p.push(format!("{at} must be an object"));
                continue;
            }
            let id = str_field(r, "id").unwrap_or("");
            let kind = str_field(r, "kind").unwrap_or("");
            if !id_ok(id) {
                p.push(format!(
                    "{at}: id {id:?} must be written out: letters, digits, '-', '_' and '.'"
                ));
            } else if !ids.insert(id) {
                p.push(format!("{at}: duplicate id {id:?}"));
            }
            if kind != MODULE_KIND && !RESOURCE_KINDS.contains(&kind) {
                p.push(format!(
                    "{at}: kind {kind:?} must be written out: {MODULE_KIND}, {}",
                    RESOURCE_KINDS.join(", ")
                ));
            }
            if kind == MODULE_KIND {
                if let Err(why) = ModuleUse::read(r) {
                    p.push(format!("{at}: {why}"));
                }
            }
            if kind == "command" {
                for key in ["run", "unless", "onlyif"] {
                    if str_field(r, key).is_some_and(holds_value) {
                        p.push(format!("{at}: {key}: {LIST_OF_WORDS}"));
                    }
                }
            }
            each_text(r, &mut |s, is_key| {
                if is_key && !tokens(s).is_empty() {
                    p.push(format!(
                        "{at}: the name of a field must be written out: {s:?}"
                    ));
                }
                for t in tokens(s) {
                    if let Some(why) = self.undeclared(&t) {
                        p.push(format!("{at}: {why}"));
                    }
                }
            });
        }
    }

    fn undeclared(&self, t: &Token) -> Option<String> {
        let name = t.name;
        match t.scope {
            "inputs" if !self.spec.input_schema.properties.contains_key(name) => Some(format!(
                "((inputs.{name})) is used but spec.input_schema does not declare {name}"
            )),
            "secret" if !self.spec.secrets.iter().any(|s| s == name) => Some(format!(
                "((secret.{name})) is used but spec.secrets does not ask for {name}"
            )),
            "vars" => Some(format!(
                "((vars.{name})) belongs to a state; a module takes inputs"
            )),
            _ => None,
        }
    }

    fn output_problems(&self, p: &mut Vec<String>) {
        for (name, output) in &self.spec.outputs {
            let at = format!("spec.outputs.{name}");
            if !ident_ok(name) {
                p.push(format!(
                    "{at}: a name is letters, digits and '_', not starting with a digit"
                ));
            }
            match (&output.value, &output.resource) {
                (Some(value), None) => {
                    let used = tokens(value);
                    if used.iter().any(|t| t.scope == "secret") {
                        p.push(format!("{at}: an output is never made from a secret"));
                    } else if value.replace("((inputs.", "").contains("((") {
                        p.push(format!("{at}: an output is made from inputs only"));
                    }
                    for t in &used {
                        if let Some(why) = self.undeclared(t) {
                            p.push(format!("{at}: {why}"));
                        }
                    }
                }
                (None, Some(id)) => {
                    let there = self.spec.resources.iter().any(|r| {
                        str_field(r, "id") == Some(id.as_str())
                            && str_field(r, "kind") != Some(MODULE_KIND)
                    });
                    if !there {
                        p.push(format!("{at}: no resource has the id {id:?}"));
                    }
                }
                _ => p.push(format!("{at} needs one of value and resource")),
            }
        }
    }

    /// Every input's value: as handed over, or its default, which was checked
    /// when the module was read.
    fn inputs(
        &self,
        with: &BTreeMap<String, Value>,
        patterns: &Patterns,
    ) -> Result<BTreeMap<String, Value>, String> {
        let schema = &self.spec.input_schema;
        if let Some(name) = with.keys().find(|k| !schema.properties.contains_key(*k)) {
            return Err(format!("the module has no input {name}"));
        }
        let mut values = BTreeMap::new();
        for (name, property) in &schema.properties {
            let value = match (with.get(name), &property.default) {
                (Some(value), _) => property.accept(name, value, patterns.get(name))?,
                (None, Some(default)) => property.read_as_type(default),
                (None, None) => return Err(format!("the module needs the input {name}")),
            };
            values.insert(name.clone(), value);
        }
        Ok(values)
    }
}

/// A resource of kind `module`: one use of a published module.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModuleUse {
    #[serde(rename = "id")]
    _id: String,
    #[serde(rename = "kind")]
    _kind: String,
    module: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    sha256: Option<String>,
    #[serde(default)]
    with: BTreeMap<String, Value>,
    /// The module's name of a secret to the name its user has for it.
    #[serde(default)]
    secrets: BTreeMap<String, String>,
}

impl ModuleUse {
    fn read(r: &Value) -> Result<Self, String> {
        let used: Self = serde_json::from_value(r.clone()).map_err(|e| e.to_string())?;
        if !exact_version(&used.version) {
            return Err(format!(
                "module {} needs an exact version, such as 1.2.0, not {:?}",
                used.module, used.version
            ));
        }
        if let Some(name) = used.secrets.values().find(|name| !ident_ok(name)) {
            return Err(format!(
                "secrets hands over a secret by its name, not {name:?}"
            ));
        }
        Ok(used)
    }
}

/// One use of a module in an expanded state, for the plan and its card.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct UsedModule {
    /// The use's id; its resources' ids begin with it and a `/`.
    pub id: String,
    pub name: String,
    pub version: String,
    pub sha256: String,
}

/// What a state's resources are once its modules are replaced.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Expansion {
    pub resources: Vec<Value>,
    pub modules: Vec<UsedModule>,
}

/// Replace every module in a state's `resources` by its own, for one host.
/// `vars` are the state's values on that host, which a module takes as
/// inputs; `lookup` answers a published module's text by name and version.
/// The text of a resource that is no part of a module is left as written.
pub fn expand(
    resources: &[Value],
    vars: &BTreeMap<String, String>,
    lookup: &dyn Fn(&str, &str) -> Option<String>,
) -> Result<Expansion, String> {
    if !resources
        .iter()
        .any(|r| str_field(r, "kind") == Some(MODULE_KIND))
    {
        return Ok(Expansion {
            resources: resources.to_vec(),
            modules: Vec::new(),
        });
    }
    let mut expander = Expander {
        lookup,
        resources: Vec::new(),
        modules: Vec::new(),
        ids: HashSet::new(),
        read: HashMap::new(),
        bytes: 0,
        rendered: 0,
    };
    let mut state = Scope {
        prefix: String::new(),
        module: None,
        vars,
        outputs: BTreeMap::new(),
        ids: BTreeSet::new(),
    };
    expander.list(resources, &mut state, 0, &mut Vec::new())?;
    Ok(Expansion {
        resources: expander.resources,
        modules: expander.modules,
    })
}

/// The digest an approval is for: the expansion on every host, by its name.
pub fn expansions_sha256(by_host: &BTreeMap<String, Expansion>) -> String {
    let text = serde_json::to_string(by_host).expect("JSON values with string keys serialize");
    crate::domain::run_tree::sha256_hex(text.as_bytes())
}

/// What the names in a text stand for: in the state itself, or in a module.
struct Scope<'a> {
    prefix: String,
    module: Option<Given>,
    vars: &'a BTreeMap<String, String>,
    /// The outputs of the modules used so far, by the use's id.
    outputs: BTreeMap<String, BTreeMap<String, Value>>,
    ids: BTreeSet<String>,
}

/// What a module was given: its inputs, and for each secret it asks for the
/// name the state has for it.
struct Given {
    inputs: BTreeMap<String, Value>,
    secrets: BTreeMap<String, String>,
}

impl Scope<'_> {
    fn id(&self, local: &str) -> String {
        if self.prefix.is_empty() {
            local.to_string()
        } else {
            format!("{}/{local}", self.prefix)
        }
    }

    fn value(&self, t: &Token) -> Result<&Value, String> {
        let found = match t.scope {
            "inputs" => self.module.as_ref().and_then(|m| m.inputs.get(t.name)),
            _ => t
                .name
                .rsplit_once('.')
                .and_then(|(id, name)| self.outputs.get(id)?.get(name)),
        };
        found.ok_or_else(|| format!("(({}.{})) names nothing that is there yet", t.scope, t.name))
    }
}

/// A module's text once it was read and checked.
struct Published {
    sha256: String,
    manifest: ModuleManifest,
    patterns: Patterns,
}

/// Refuses a use that does not name the text by its digest.
fn names_the_digest(named: Option<&str>, digest: &str, label: &str) -> Result<(), String> {
    match named {
        Some(named) if named == digest => Ok(()),
        Some(named) => Err(format!(
            "{label} has the SHA-256 {digest}; {named} is not the version the state names"
        )),
        None => Err(format!("{label} needs its digest; add sha256: {digest}")),
    }
}

/// One word of a command, and whether an input is in it.
struct Word {
    value: Value,
    from_input: bool,
}

struct Expander<'a> {
    lookup: &'a dyn Fn(&str, &str) -> Option<String>,
    resources: Vec<Value>,
    modules: Vec<UsedModule>,
    ids: HashSet<String>,
    /// The modules read so far, by name and version, so that one used often
    /// is read once.
    read: HashMap<(String, String), Rc<Published>>,
    /// The bytes of `resources`.
    bytes: usize,
    /// The bytes written while rendering, so that no single text grows
    /// without end before it is counted in `bytes`.
    rendered: usize,
}

impl Expander<'_> {
    fn list(
        &mut self,
        resources: &[Value],
        scope: &mut Scope,
        depth: usize,
        chain: &mut Vec<(String, String)>,
    ) -> Result<(), String> {
        for r in resources {
            let local = str_field(r, "id").unwrap_or("");
            if str_field(r, "kind") == Some(MODULE_KIND) {
                self.module(r, local, scope, depth, chain)?;
            } else {
                let id = scope.id(local);
                let done = match r.as_object() {
                    // The state's own resource, with nothing of a module in it.
                    Some(_) if scope.module.is_none() && !names_a_value(r) => r.clone(),
                    Some(fields) => self
                        .resource(fields, &id, scope)
                        .map_err(|why| format!("{id}: {why}"))?,
                    None => r.clone(),
                };
                self.push(id, done)?;
            }
            scope.ids.insert(local.to_string());
        }
        Ok(())
    }

    fn push(&mut self, id: String, resource: Value) -> Result<(), String> {
        // A resource without an id is refused when the state is checked.
        if !id.is_empty() && !self.ids.insert(id.clone()) {
            return Err(format!("two resources have the id {id:?}"));
        }
        self.bytes += resource.to_string().len();
        if self.bytes > MAX_BYTES {
            return Err(TOO_BIG.into());
        }
        if self.resources.len() == MAX_RESOURCES {
            return Err(format!(
                "the modules of this state become more than {MAX_RESOURCES} resources"
            ));
        }
        self.resources.push(resource);
        Ok(())
    }

    /// The module a use names, read at its first use. Every use must name its
    /// digest.
    fn published(
        &mut self,
        key: &(String, String),
        sha256: Option<&str>,
        label: &str,
    ) -> Result<Rc<Published>, String> {
        if let Some(found) = self.read.get(key) {
            names_the_digest(sha256, &found.sha256, label)?;
            return Ok(Rc::clone(found));
        }
        if self.read.len() == MAX_MODULES {
            return Err(format!(
                "{label}: a state uses at most {MAX_MODULES} different modules"
            ));
        }
        let text = (self.lookup)(&key.0, &key.1).ok_or_else(|| format!("{label} was not found"))?;
        let digest = module_sha256(&text);
        names_the_digest(sha256, &digest, label)?;
        let (manifest, patterns) = ModuleManifest::read(&text)
            .map_err(|problems| format!("{label}: {}", problems.join("; ")))?;
        if (&manifest.metadata.name, &manifest.metadata.version) != (&key.0, &key.1) {
            return Err(format!("{label}: its text names another module"));
        }
        let read = Rc::new(Published {
            sha256: digest,
            manifest,
            patterns,
        });
        self.read.insert(key.clone(), Rc::clone(&read));
        Ok(read)
    }

    fn module(
        &mut self,
        r: &Value,
        local: &str,
        scope: &mut Scope,
        depth: usize,
        chain: &mut Vec<(String, String)>,
    ) -> Result<(), String> {
        let id = scope.id(local);
        if !id_ok(local) {
            return Err(format!(
                "a module's use needs an id of letters, digits, '-', '_' and '.', not {local:?}"
            ));
        }
        if !self.ids.insert(id.clone()) {
            return Err(format!("two resources have the id {id:?}"));
        }
        let used = ModuleUse::read(r).map_err(|why| format!("{id}: {why}"))?;
        let label = format!("{id}: module {} {}", used.module, used.version);
        let key = (used.module.clone(), used.version.clone());
        if chain.contains(&key) {
            return Err(format!("{label} uses itself, and a circle is refused"));
        }
        if depth == MAX_DEPTH {
            return Err(format!("{label}: modules may be at most {MAX_DEPTH} deep"));
        }
        let published = self.published(&key, used.sha256.as_deref(), &label)?;
        let manifest = &published.manifest;

        let mut with = BTreeMap::new();
        for (name, value) in &used.with {
            let value = self
                .input(value, scope)
                .map_err(|why| format!("{label}: the input {name}: {why}"))?;
            with.insert(name.clone(), value);
        }
        let given = Given {
            inputs: manifest
                .inputs(&with, &published.patterns)
                .map_err(|why| format!("{label}: {why}"))?,
            secrets: handed_over(manifest, &used, scope).map_err(|why| format!("{label} {why}"))?,
        };
        self.modules.push(UsedModule {
            id: id.clone(),
            name: used.module,
            version: used.version,
            sha256: published.sha256.clone(),
        });

        let mut inside = Scope {
            prefix: id,
            module: Some(given),
            vars: scope.vars,
            outputs: BTreeMap::new(),
            ids: BTreeSet::new(),
        };
        chain.push(key);
        self.list(&manifest.spec.resources, &mut inside, depth + 1, chain)?;
        chain.pop();

        let mut outputs = BTreeMap::new();
        for (name, output) in &manifest.spec.outputs {
            let value = match (&output.value, &output.resource) {
                (Some(text), _) => self
                    .typed(text, &inside)
                    .map_err(|why| format!("{label}: the output {name}: {why}"))?,
                (None, resource) => {
                    Value::String(inside.id(resource.as_deref().unwrap_or_default()))
                }
            };
            outputs.insert(name.clone(), value);
        }
        scope.outputs.insert(local.to_string(), outputs);
        Ok(())
    }

    /// A value handed to an input: the state's `((vars.NAME))` and what the
    /// scope holds, never a secret.
    fn input(&mut self, v: &Value, scope: &Scope) -> Result<Value, String> {
        match v {
            Value::String(s) => {
                if tokens(s).iter().any(|t| t.scope == "secret") {
                    return Err(
                        "an input never carries a secret; hand it over by name under secrets"
                            .into(),
                    );
                }
                let mut text = s.clone();
                if scope.module.is_none() {
                    for t in tokens(s).iter().rev().filter(|t| t.scope == "vars") {
                        let value = scope
                            .vars
                            .get(t.name)
                            .ok_or_else(|| format!("the state has no value {}", t.name))?;
                        if value.contains("((") {
                            return Err(format!(
                                "the state's value {} holds \"((\", and an input opens no placeholder",
                                t.name
                            ));
                        }
                        text.replace_range(t.start..t.end, value);
                    }
                }
                self.typed(&text, scope)
            }
            Value::Array(items) => items
                .iter()
                .map(|item| self.input(item, scope))
                .collect::<Result<_, _>>()
                .map(Value::Array),
            other => Ok(other.clone()),
        }
    }

    fn resource(
        &mut self,
        fields: &Map<String, Value>,
        id: &str,
        scope: &Scope,
    ) -> Result<Value, String> {
        let kind = fields.get("kind").and_then(Value::as_str).unwrap_or("");
        let mut out = Map::new();
        for (key, v) in fields {
            let done = match key.as_str() {
                "id" => Value::String(id.to_string()),
                "kind" => v.clone(),
                "watch" => self.watch(v, scope)?,
                "run" | "unless" | "onlyif" if kind == "command" => self.command(v, scope)?,
                "spec" if kind == "pod" => self.pod(v, scope)?,
                "content" => match v {
                    Value::String(s) => Value::String(self.text(s, scope)?),
                    other => self.tree(other, scope)?,
                },
                _ => self.field(key, v, scope)?,
            };
            out.insert(key.clone(), done);
        }
        Ok(Value::Object(out))
    }

    /// `watch` names resources beside it by their own ids.
    fn watch(&mut self, v: &Value, scope: &Scope) -> Result<Value, String> {
        let Value::Array(ids) = v else {
            return Ok(v.clone());
        };
        let mut out = Vec::new();
        for watched in ids {
            out.push(match watched {
                Value::String(s) if holds_value(s) => self.typed(s, scope)?,
                Value::String(s) if scope.module.is_some() => {
                    if !scope.ids.contains(s) {
                        return Err(format!("watches {s:?}, which no earlier resource is"));
                    }
                    Value::String(scope.id(s))
                }
                other => other.clone(),
            });
        }
        Ok(Value::Array(out))
    }

    /// Any other field, with what an input may not do to a name, a path or a
    /// firewall rule.
    fn field(&mut self, key: &str, v: &Value, scope: &Scope) -> Result<Value, String> {
        let done = self.tree(v, scope)?;
        let (Value::String(written), Value::String(text)) = (v, &done) else {
            return Ok(done);
        };
        if !holds_value(written) {
            return Ok(done);
        }
        match key {
            "name" | "user" | "owner" | "group" => {
                if text.starts_with('-') && !written.starts_with('-') {
                    return Err(format!("{key} {text:?} would be read as an option"));
                }
            }
            "path" | "creates" | "cert_path" | "key_path" | "ca_path" => {
                if text.split('/').any(|part| part == "..") {
                    return Err(format!("{key} {text:?} leaves its place with \"..\""));
                }
            }
            "rule" => {
                let bare = self.render(written, scope, false)?;
                let same = text.split_whitespace().count() == bare.split_whitespace().count()
                    && text
                        .split_whitespace()
                        .zip(bare.split_whitespace())
                        .all(|(word, author)| !word.starts_with('-') || author.starts_with('-'));
                if !same {
                    return Err(format!(
                        "an input in a rule is one word and no option: {text:?}"
                    ));
                }
            }
            _ => {}
        }
        Ok(done)
    }

    fn command(&mut self, v: &Value, scope: &Scope) -> Result<Value, String> {
        match v {
            Value::String(s) if holds_value(s) => Err(LIST_OF_WORDS.into()),
            Value::Array(items) => {
                let words = self.words(items, scope, true)?;
                no_program_text(&words)?;
                Ok(Value::Array(words.into_iter().map(|w| w.value).collect()))
            }
            other => self.tree(other, scope),
        }
    }

    /// The words of a command. A list input that is a whole word becomes its
    /// entries.
    fn words(
        &mut self,
        items: &[Value],
        scope: &Scope,
        program_first: bool,
    ) -> Result<Vec<Word>, String> {
        let mut words = Vec::new();
        for (i, item) in items.iter().enumerate() {
            let Value::String(s) = item else {
                words.push(Word {
                    value: item.clone(),
                    from_input: false,
                });
                continue;
            };
            if !holds_value(s) {
                words.push(Word {
                    value: Value::String(self.text(s, scope)?),
                    from_input: false,
                });
                continue;
            }
            if program_first && i == 0 {
                return Err("an input does not choose the program a command runs".into());
            }
            if opens_program(before_value(s)) {
                return Err(format!(
                    "an input is never program text, nor the option that takes a program: {s:?}"
                ));
            }
            let made = match self.typed(s, scope)? {
                Value::Array(entries) => entries
                    .iter()
                    .map(plain_text)
                    .collect::<Result<Vec<String>, String>>()?,
                single => vec![plain_text(&single)?],
            };
            for word in made {
                if word.starts_with('-') && !s.starts_with('-') {
                    return Err(format!("the word {word:?} would be read as an option"));
                }
                words.push(Word {
                    value: Value::String(word),
                    from_input: true,
                });
            }
        }
        Ok(words)
    }

    /// A pod's spec is YAML in a string. An input goes into the document that
    /// was read, never into its text, so it cannot add a field. The document
    /// is written again with every text in quotes, because a secret's value is
    /// put into that text later and must stay inside the text it is for.
    fn pod(&mut self, v: &Value, scope: &Scope) -> Result<Value, String> {
        let Value::String(spec) = v else {
            return self.tree(v, scope);
        };
        if !holds_value(spec) {
            return Ok(Value::String(self.text(spec, scope)?));
        }
        // Counted as written too: a comment is read and is not in the result.
        self.grow(spec.len())?;
        let mut documents = Vec::new();
        for document in serde_yaml::Deserializer::from_str(spec) {
            let document = Value::deserialize(document).map_err(|e| format!("spec: {e}"))?;
            if document.is_null() {
                continue;
            }
            let done = self.tree(&document, scope)?;
            stays_in_place(&document, &done)?;
            documents.push(in_quotes(&done)?);
        }
        Ok(Value::String(documents.join("---\n")))
    }

    fn tree(&mut self, v: &Value, scope: &Scope) -> Result<Value, String> {
        match v {
            Value::String(s) => self.typed(s, scope),
            Value::Array(items) => items
                .iter()
                .map(|item| self.tree(item, scope))
                .collect::<Result<_, _>>()
                .map(Value::Array),
            Value::Object(fields) => {
                let mut out = Map::new();
                // A container's program is its command and its args together.
                // Without a command, an image that names no program of its own
                // runs the first of the args.
                let names_program = fields
                    .get("command")
                    .is_some_and(|c| !c.is_null() && c.as_array().is_none_or(|c| !c.is_empty()));
                let mut words = Vec::new();
                for key in ["command", "args"] {
                    let items = match fields.get(key) {
                        Some(Value::Array(items)) => items.clone(),
                        Some(Value::String(s)) if holds_value(s) => vec![Value::String(s.clone())],
                        _ => continue,
                    };
                    let an_option = str_entry(&items, 0).is_some_and(|s| s.starts_with('-'));
                    let program_first = key == "command" || (!names_program && !an_option);
                    let made = self.words(&items, scope, program_first)?;
                    let values = made.iter().map(|w| w.value.clone()).collect();
                    out.insert(key.to_string(), Value::Array(values));
                    words.extend(made);
                }
                no_program_text(&words)?;
                for (key, item) in fields {
                    if !tokens(key).is_empty() {
                        return Err(format!("the name of a field must be written out: {key:?}"));
                    }
                    if !out.contains_key(key) {
                        out.insert(key.clone(), self.tree(item, scope)?);
                    }
                }
                Ok(Value::Object(out))
            }
            other => Ok(other.clone()),
        }
    }

    /// A text that is one input or output and nothing else keeps its type.
    fn typed(&mut self, s: &str, scope: &Scope) -> Result<Value, String> {
        if let [only] = tokens(s).as_slice() {
            if (only.start, only.end) == (0, s.len()) && is_value(only) {
                let value = scope.value(only)?.clone();
                self.grow(value.to_string().len())?;
                return Ok(value);
            }
        }
        self.text(s, scope).map(Value::String)
    }

    /// `s` with its inputs and outputs filled in and its secrets under the
    /// state's names. Refused when a value, together with the author's text,
    /// opens a placeholder that the author did not write.
    fn text(&mut self, s: &str, scope: &Scope) -> Result<String, String> {
        let text = self.render(s, scope, true)?;
        let bare = self.render(s, scope, false)?;
        let opened = opens(&text);
        let left = |o: &String| o.starts_with("inputs.") || o.starts_with("outputs.");
        if opened != opens(&bare) || opened.iter().any(left) {
            return Err(format!(
                "an input is a value and opens no placeholder; \"((\" and \"))\" do not pair up in {:?}",
                s.chars().take(80).collect::<String>()
            ));
        }
        Ok(text)
    }

    /// `s` rendered, each value itself or, for comparison, one plain letter.
    fn render(&mut self, s: &str, scope: &Scope, values: bool) -> Result<String, String> {
        let mut out = String::with_capacity(s.len());
        let mut last = 0;
        for t in tokens(s) {
            out.push_str(&s[last..t.start]);
            match (t.scope, &scope.module) {
                ("inputs" | "outputs", _) if values => {
                    out.push_str(&plain_text(scope.value(&t)?)?);
                }
                ("inputs" | "outputs", _) => out.push('x'),
                ("secret", Some(given)) => {
                    let name = given.secrets.get(t.name).ok_or_else(|| {
                        format!("the module does not ask for the secret {}", t.name)
                    })?;
                    out.push_str("((secret.");
                    out.push_str(name);
                    out.push_str("))");
                }
                _ => out.push_str(&s[t.start..t.end]),
            }
            last = t.end;
            if self.rendered + out.len() > 4 * MAX_BYTES {
                return Err(TOO_BIG.into());
            }
        }
        out.push_str(&s[last..]);
        self.grow(out.len())?;
        Ok(out)
    }

    fn grow(&mut self, bytes: usize) -> Result<(), String> {
        self.rendered += bytes;
        if self.rendered > 4 * MAX_BYTES {
            return Err(TOO_BIG.into());
        }
        Ok(())
    }
}

/// For each secret the module asks for, the name the state has for it.
fn handed_over(
    manifest: &ModuleManifest,
    used: &ModuleUse,
    scope: &Scope,
) -> Result<BTreeMap<String, String>, String> {
    if let Some(name) = used
        .secrets
        .keys()
        .find(|name| !manifest.spec.secrets.contains(name))
    {
        return Err(format!("does not ask for the secret {name}"));
    }
    let mut names = BTreeMap::new();
    for name in &manifest.spec.secrets {
        let theirs = used
            .secrets
            .get(name)
            .ok_or_else(|| format!("asks for the secret {name}; hand one over under secrets"))?;
        let root = match &scope.module {
            None => theirs,
            Some(given) => given
                .secrets
                .get(theirs)
                .ok_or_else(|| format!("is handed the secret {theirs}, which its user has not"))?,
        };
        names.insert(name.clone(), root.clone());
    }
    Ok(names)
}

/// Refuses an input among the words of a program that runs what it is given,
/// and after an option that takes a program, whatever program has it.
fn no_program_text(words: &[Word]) -> Result<(), String> {
    if !words.iter().any(|word| word.from_input) {
        return Ok(());
    }
    let mut option = None;
    let mut engine = false;
    for word in words {
        let text = word.value.as_str().unwrap_or("");
        if let Some(option) = option.filter(|_| word.from_input) {
            return Err(format!(
                "an input is never program text, and {option:?} before it takes a program"
            ));
        }
        if runs_text(text) || (engine && STARTS.contains(&text)) {
            return Err(format!(
                "an input is never program text, and {text:?} runs what it is given"
            ));
        }
        engine |= ENGINES.contains(&program_name(text));
        if takes_program(text) {
            option = Some(text);
        }
    }
    Ok(())
}

/// A program's name without its folder.
fn program_name(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// Whether `word` is one of [`RUNS_TEXT`], with or without a version after it.
fn runs_text(word: &str) -> bool {
    let name = program_name(word);
    let bare = name.trim_end_matches(|c: char| c.is_ascii_digit() || matches!(c, '.' | '-'));
    RUNS_TEXT.contains(&name) || RUNS_TEXT.contains(&bare)
}

/// Whether `word` is an option that takes a program or its text: one of
/// [`TAKES_PROGRAM`], or up to three letters that end with `c` or `e`, as in
/// `-c` and `-lc`.
fn takes_program(word: &str) -> bool {
    let option = word.split('=').next().unwrap_or(word);
    let short = option.strip_prefix('-').is_some_and(|letters| {
        letters.len() <= 3
            && letters.chars().all(|c| c.is_ascii_alphabetic())
            && letters.ends_with(['c', 'e'])
    });
    short || TAKES_PROGRAM.contains(&option)
}

/// Whether an input that comes right after `before` in one word would be the
/// program of an option, or the option itself.
fn opens_program(before: &str) -> bool {
    let attached = before.starts_with("-c") || before.starts_with("-e");
    matches!(before, "-" | "--") || takes_program(before) || (attached && !before.contains('='))
}

/// The author's text before the first input or output in `s`.
fn before_value(s: &str) -> &str {
    let start = tokens(s)
        .iter()
        .find(|t| is_value(t))
        .map_or(0, |t| t.start);
    &s[..start]
}

/// Refuses a text of a pod that an input went into and that climbs out of its
/// folder. `written` is the document before its inputs, `done` after.
fn stays_in_place(written: &Value, done: &Value) -> Result<(), String> {
    match (written, done) {
        (Value::Object(written), Value::Object(done)) => written
            .iter()
            .filter_map(|(key, item)| Some((item, done.get(key)?)))
            .try_for_each(|(item, done)| stays_in_place(item, done)),
        // With an input among its entries a list may have grown.
        (Value::Array(items), Value::Array(done))
            if !items.iter().any(|i| i.as_str().is_some_and(holds_value)) =>
        {
            items
                .iter()
                .zip(done)
                .try_for_each(|(item, done)| stays_in_place(item, done))
        }
        _ if names_a_value(written) => {
            let mut left = None;
            each_text(done, &mut |s, _| {
                if climbs(s) {
                    left = Some(s.to_string());
                }
            });
            match left {
                Some(text) => Err(format!("{text:?} leaves its place with \"..\"")),
                None => Ok(()),
            }
        }
        _ => Ok(()),
    }
}

/// Whether `..` is a part of a path in `s`, alone or behind an option or
/// another path, as in `--volume=/srv:../etc`.
fn climbs(s: &str) -> bool {
    s.split(['/', ':', '=', ',', '\n']).any(|part| part == "..")
}

/// `document` as JSON, which is YAML with every text in quotes. A character
/// that YAML would take for a line's end, or not take at all, is escaped.
fn in_quotes(document: &Value) -> Result<String, String> {
    let text = serde_json::to_string_pretty(document).map_err(|e| format!("spec: {e}"))?;
    let mut out = String::with_capacity(text.len() + 1);
    for c in text.chars() {
        let escaped = c.is_control() || matches!(c, '\u{2028}' | '\u{2029}' | '\u{feff}');
        if escaped && c != '\n' {
            out.push_str(&format!("\\u{:04x}", u32::from(c)));
        } else {
            out.push(c);
        }
    }
    out.push('\n');
    Ok(out)
}

fn plain_text(v: &Value) -> Result<String, String> {
    match v {
        Value::String(s) => Ok(s.clone()),
        Value::Bool(_) | Value::Number(_) => Ok(v.to_string()),
        _ => Err("a list stands alone, not inside other text".into()),
    }
}

/// `((SCOPE.NAME))` in a text, spaces allowed inside the parens.
struct Token<'a> {
    start: usize,
    end: usize,
    scope: &'a str,
    name: &'a str,
}

fn is_value(t: &Token) -> bool {
    matches!(t.scope, "inputs" | "outputs")
}

/// The names in `s` that this file resolves, found as the state's own
/// resolver finds them.
fn tokens(s: &str) -> Vec<Token<'_>> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(start) = s[from..].find("((").map(|i| i + from) {
        let Some(close) = s[start + 2..].find("))").map(|i| i + start + 2) else {
            break;
        };
        let end = close + 2;
        if let Some((scope, name)) = s[start + 2..close].trim().split_once('.') {
            if matches!(scope, "inputs" | "outputs" | "secret" | "vars") {
                out.push(Token {
                    start,
                    end,
                    scope,
                    name,
                });
            }
        }
        from = end;
    }
    out
}

/// Every placeholder of any scope that some reader could find in `s`, from
/// each `((` on, so also where they overlap.
fn opens(s: &str) -> Vec<String> {
    let bytes = s.as_bytes();
    let mut found = Vec::new();
    let mut close = None;
    for i in (0..bytes.len().saturating_sub(1)).rev() {
        match (&bytes[i..i + 2], close) {
            (b"))", _) => close = Some(i),
            (b"((", Some(end)) => {
                let inner = s[i + 2..end].trim_start();
                let scope = [
                    "inputs.",
                    "outputs.",
                    "secret.",
                    "vars.",
                    "platform.",
                    "facts.",
                ];
                if scope.iter().any(|scope| inner.starts_with(scope)) {
                    found.push(inner.chars().take(64).collect());
                }
            }
            _ => {}
        }
    }
    found
}

fn holds_value(s: &str) -> bool {
    tokens(s).iter().any(is_value)
}

fn names_a_value(v: &Value) -> bool {
    let mut found = false;
    each_text(v, &mut |s, _| found |= holds_value(s));
    found
}

/// Every string in `v`, and whether it is the name of a field.
fn each_text(v: &Value, f: &mut dyn FnMut(&str, bool)) {
    match v {
        Value::String(s) => f(s, false),
        Value::Array(items) => items.iter().for_each(|item| each_text(item, f)),
        Value::Object(fields) => fields.iter().for_each(|(key, item)| {
            f(key, true);
            each_text(item, f);
        }),
        _ => {}
    }
}

fn str_field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

fn str_entry(items: &[Value], i: usize) -> Option<&str> {
    items.get(i).and_then(Value::as_str)
}

fn ident_ok(name: &str) -> bool {
    name.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn id_ok(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// The names a host state may have.
fn name_ok(name: &str) -> bool {
    let ok = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    name.len() <= 63
        && name.chars().next().is_some_and(ok)
        && name.chars().all(|c| ok(c) || matches!(c, '-' | '.'))
}

/// One SemVer version, `1.2.0` or `1.2.0-rc.1`: no range and no build part.
fn exact_version(version: &str) -> bool {
    let number = |n: &str| {
        !n.is_empty()
            && n.len() <= 9
            && n.bytes().all(|b| b.is_ascii_digit())
            && (n == "0" || !n.starts_with('0'))
    };
    let (core, before) = match version.split_once('-') {
        Some((core, before)) => (core, Some(before)),
        None => (version, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    let before_ok = match before {
        None => true,
        Some(before) => before.split('.').all(|part| {
            !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        }),
    };
    version.len() <= 64 && parts.len() == 3 && parts.iter().all(|n| number(n)) && before_ok
}

#[cfg(test)]
#[path = "state_module_tests.rs"]
mod tests;
