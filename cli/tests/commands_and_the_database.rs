// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Only the server applies migrations. A command of the `aegis` CLI that opens
//! the node's database takes it as it is.

use std::path::Path;

/// Tests of the server's start beside the commands'.
const TESTS: &str = "database_schema_tests.rs";

fn sources(dir: &Path, found: &mut Vec<(String, String)>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, found);
        } else if path.extension().is_some_and(|e| e == "rs") && !path.ends_with(TESTS) {
            let text = std::fs::read_to_string(&path).unwrap();
            found.push((path.display().to_string(), text));
        }
    }
}

#[test]
fn no_command_opens_the_database_as_the_server_does() {
    let mut commands = Vec::new();
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/commands");
    sources(&dir, &mut commands);
    let calls = |name: &str| -> Vec<&str> {
        commands
            .iter()
            .filter(|(_, text)| text.contains(&format!("{name}(")))
            .map(|(path, _)| path.as_str())
            .collect()
    };
    assert_eq!(calls("connect_postgres"), Vec::<&str>::new());
    assert_eq!(calls("apply_migrations"), Vec::<&str>::new());
    assert_eq!(
        calls("connect_postgres_as_it_is").len(),
        2,
        "node.rs and daemon.rs open it"
    );
}
