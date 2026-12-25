// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The workflow domain types do not depend on the engine that runs them
//! (ADR-022): `domain/workflow.rs` names no module of this crate outside
//! `domain`, and no file of the domain layer names a Temporal module or crate.
//!
//! The check reads the source, comments left out: `domain` is a module of
//! this crate, beside the Temporal client, so Cargo itself cannot tell them
//! apart.

use std::path::{Path, PathBuf};

/// What a dependency on Temporal reads as in code: this crate's own modules
/// for it, and the published crates.
const TEMPORAL: [&str; 6] = [
    "temporal_client::",
    "temporal_event_listener::",
    "temporal_mapper::",
    "temporal_proto::",
    "temporal_sdk",
    "temporalio",
];

fn domain() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src/domain")
}

/// The file's lines of code with their numbers; comment lines are left out.
fn code_lines(file: &Path) -> Vec<(usize, String)> {
    std::fs::read_to_string(file)
        .unwrap_or_else(|e| panic!("read {}: {e}", file.display()))
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim_start().starts_with("//"))
        .map(|(index, line)| (index + 1, line.to_string()))
        .collect()
}

fn rust_files(folder: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(folder).expect("read the domain folder") {
        let path = entry.expect("read a domain entry").path();
        if path.is_dir() {
            rust_files(&path, found);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            found.push(path);
        }
    }
}

#[test]
fn the_workflow_types_name_no_module_outside_the_domain() {
    let file = domain().join("workflow.rs");
    let code = code_lines(&file);
    for name in [
        "struct Workflow ",
        "struct WorkflowSpec ",
        "struct WorkflowState ",
    ] {
        assert!(
            code.iter().any(|(_, line)| line.contains(name)),
            "{name}is defined in {}",
            file.display()
        );
    }
    let outside: Vec<String> = code
        .iter()
        .filter(|(_, line)| {
            line.match_indices("crate::")
                .any(|(at, found)| !line[at + found.len()..].starts_with("domain::"))
        })
        .map(|(number, line)| format!("workflow.rs:{number}: {}", line.trim()))
        .collect();
    assert!(outside.is_empty(), "{}", outside.join("\n"));
}

#[test]
fn no_domain_file_names_temporal() {
    let mut files = Vec::new();
    rust_files(&domain(), &mut files);
    assert!(files.len() > 10, "the domain layer was found");
    let mut named = Vec::new();
    for file in &files {
        for (number, line) in code_lines(file) {
            if TEMPORAL.iter().any(|name| line.contains(name)) {
                named.push(format!("{}:{number}: {}", file.display(), line.trim()));
            }
        }
    }
    assert!(named.is_empty(), "{}", named.join("\n"));
}
