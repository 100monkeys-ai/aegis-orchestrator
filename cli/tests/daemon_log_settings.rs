// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The daemon's log follows `spec.observability.logging`: its level, its
//! format and its file, and the variables and the flag that go before them.
//!
//! Each test starts the daemon on a configuration it reads and then refuses
//! (its `apiVersion` is none), so it logs its first lines and ends.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// A line every start of the daemon logs at INFO.
const FIRST: &str = "AEGIS daemon starting";

struct Node {
    dir: tempfile::TempDir,
}

impl Node {
    /// A node whose `spec.observability` is `observability`, in YAML's flow form.
    fn new(observability: &str) -> Self {
        let dir = tempfile::tempdir().expect("a directory");
        let node = Self { dir };
        std::fs::write(
            node.path("aegis-config.yaml"),
            format!(
                "apiVersion: none\nkind: NodeConfig\nmetadata:\n  name: log-settings\nspec:\n  node:\n    id: log-settings\n    type: orchestrator\n  observability: {observability}\n"
            ),
        )
        .expect("the configuration is written");
        node
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn aegis(&self, args: &[&str], variables: &[(&str, &str)]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_aegis"));
        command
            .arg("--config")
            .arg(self.path("aegis-config.yaml"))
            .args(args)
            .env("HOME", self.dir.path())
            .env("TMPDIR", self.dir.path())
            .env("AEGIS_PID_FILE", self.path("aegis.pid"))
            .stdin(Stdio::null());
        for name in [
            "RUST_LOG",
            "AEGIS_LOG_LEVEL",
            "AEGIS_LOG_FORMAT",
            "AEGIS_OTLP_ENDPOINT",
            "NO_COLOR",
        ] {
            command.env_remove(name);
        }
        command.envs(variables.iter().copied());
        command
    }

    /// What the daemon writes to stdout when it starts.
    fn log(&self, args: &[&str], variables: &[(&str, &str)]) -> String {
        let out = self
            .aegis(&[&["--daemon"][..], args].concat(), variables)
            .output()
            .expect("aegis runs");
        String::from_utf8(out.stdout).expect("the log is text")
    }
}

fn first_line(log: &str) -> &str {
    log.lines()
        .find(|line| line.contains(FIRST))
        .unwrap_or_else(|| panic!("no line says {FIRST:?}:\n{log}"))
}

fn is_json(line: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(line).is_ok()
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[test]
fn json_is_one_object_a_line() {
    let log = Node::new("{ logging: { format: json } }").log(&[], &[]);
    let line: serde_json::Value =
        serde_json::from_str(first_line(&log)).unwrap_or_else(|e| panic!("{e}:\n{log}"));
    assert_eq!(line["level"], "INFO");
    assert_eq!(line["target"], "aegis_orchestrator::daemon::server");
    assert!(line["timestamp"].is_string(), "{line}");
    assert!(
        line["fields"]["message"]
            .as_str()
            .is_some_and(|message| message.starts_with(FIRST)),
        "{line}"
    );
}

#[test]
fn the_format_is_text_unless_json_is_asked_for() {
    for observability in ["{}", "{ logging: { level: info } }"] {
        let log = Node::new(observability).log(&[], &[]);
        assert!(!is_json(first_line(&log)), "{observability}:\n{log}");
    }
}

#[test]
fn the_format_variable_goes_before_the_file() {
    let text = Node::new("{ logging: { format: text } }");
    let log = text.log(&[], &[("AEGIS_LOG_FORMAT", "json")]);
    assert!(is_json(first_line(&log)), "{log}");

    let json = Node::new("{ logging: { format: json } }");
    let log = json.log(&[], &[("AEGIS_LOG_FORMAT", "text")]);
    assert!(!is_json(first_line(&log)), "{log}");

    // A node that says nothing of its log reads the variable too, and an
    // empty variable is one that is not set.
    let log = Node::new("{}").log(&[], &[("AEGIS_LOG_FORMAT", "json")]);
    assert!(is_json(first_line(&log)), "{log}");
    let log = json.log(&[], &[("AEGIS_LOG_FORMAT", "")]);
    assert!(is_json(first_line(&log)), "{log}");
}

#[test]
fn the_level_is_the_files_unless_a_flag_or_a_variable_says_another() {
    type Case<'a> = (&'a [&'a str], &'a [(&'a str, &'a str)], bool);
    let cases: [Case; 5] = [
        (&[], &[], false),
        (&["--log-level", "info"], &[], true),
        (&[], &[("AEGIS_LOG_LEVEL", "info")], true),
        (&[], &[("RUST_LOG", "info")], true),
        (&["--log-level", "info"], &[("RUST_LOG", "error")], false),
    ];
    let quiet = Node::new("{ logging: { level: error } }");
    for (args, variables, logged) in cases {
        let log = quiet.log(args, variables);
        assert_eq!(
            log.contains(FIRST),
            logged,
            "{args:?} {variables:?}:\n{log}"
        );
    }
}

#[test]
fn a_log_file_is_written_beside_stdout_and_added_to() {
    for format in ["text", "json"] {
        let node = Node::new(&format!(
            "{{ logging: {{ format: {format}, file: daemon.log }} }}"
        ));
        let start = || {
            let out = node
                .aegis(&["--daemon"], &[])
                .current_dir(node.dir.path())
                .output()
                .expect("aegis runs");
            String::from_utf8(out.stdout).expect("the log is text")
        };
        assert!(start().contains(FIRST), "stdout has it too");
        assert!(start().contains(FIRST), "stdout has it too");

        let file = read(&node.path("daemon.log"));
        assert_eq!(file.matches(FIRST).count(), 2, "{file}");
        assert!(
            !file.contains('\u{1b}'),
            "colours are for a terminal: {file}"
        );
        assert_eq!(is_json(first_line(&file)), format == "json", "{file}");
    }
}

#[test]
fn a_value_that_cannot_be_applied_is_named_and_the_next_one_stands() {
    let log =
        Node::new("{ logging: { level: loud, format: xml, file: no-such-directory/daemon.log } }")
            .log(&[], &[("AEGIS_LOG_FORMAT", "yaml")]);
    for named in [
        "loud",
        "xml",
        "yaml",
        "AEGIS_LOG_FORMAT",
        "no-such-directory/daemon.log",
    ] {
        assert!(log.contains(named), "{named} is passed over:\n{log}");
    }
    assert!(!is_json(first_line(&log)), "{log}");
}

#[test]
fn a_tracing_block_is_named_as_one_that_changes_nothing() {
    let named = "spec.observability.tracing";
    let log = Node::new("{ tracing: { enabled: true } }").log(&[], &[]);
    assert!(log.contains(named), "{log}");
    let log = Node::new("{ logging: { level: info } }").log(&[], &[]);
    assert!(!log.contains(named), "{log}");
}

/// A command prints for the person who runs it: the settings are the daemon's.
#[test]
fn a_commands_output_is_not_the_daemons_log() {
    let node = Node::new("{ logging: { format: json, file: daemon.log } }");
    let out = node
        .aegis(&["daemon", "status"], &[("AEGIS_LOG_FORMAT", "json")])
        .current_dir(node.dir.path())
        .output()
        .expect("aegis runs");
    let printed = String::from_utf8_lossy(&out.stdout);
    assert!(!printed.lines().any(is_json), "{printed}");
    assert!(!node.path("daemon.log").exists());
}

/// `aegis --log-level info daemon start` starts a daemon that logs at info.
#[cfg(unix)]
#[test]
fn the_daemon_a_command_starts_is_given_its_level() {
    let node = Node::new("{ logging: { level: error } }");
    let out = node
        .aegis(&["--log-level", "info", "daemon", "start"], &[])
        .output()
        .expect("aegis runs");
    assert!(out.status.success(), "{out:?}");

    let log = node.path("aegis.out");
    let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !read(&log).contains(FIRST) {
        assert!(
            std::time::Instant::now() < until,
            "the daemon logged nothing at info: {}",
            read(&log)
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}
