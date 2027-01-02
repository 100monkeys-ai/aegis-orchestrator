// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! CodeQL is the one check that stays on GitHub when this repository's checks
//! move to Carbon (Carbon Forge ADR-0229 D1.6, zaru ITEM-719): its licence
//! allows it in a pipeline only for open source hosted on GitHub.com.

use serde_yaml::Value;

const CODEQL: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../.github/workflows/codeql.yml"
);

/// The cutover removes the workflows whose jobs run on Carbon. CodeQL has no
/// such job, so it needs a file of its own that starts by itself. Removing that
/// file fails here, so the scan cannot end unnoticed.
#[test]
fn codeql_stays_on_github_in_a_workflow_that_needs_no_other() {
    let workflow: Value =
        serde_yaml::from_str(&std::fs::read_to_string(CODEQL).expect("codeql.yml is readable"))
            .expect("codeql.yml is YAML");
    let keys = |v: &Value| -> Vec<String> {
        let mut keys: Vec<String> = v
            .as_mapping()
            .expect("a mapping")
            .keys()
            .map(|k| k.as_str().expect("a string key").to_string())
            .collect();
        keys.sort();
        keys
    };
    assert_eq!(keys(&workflow["on"]), ["pull_request", "push", "schedule"]);
    let every_push: Value = serde_yaml::from_str("branches: [main]").unwrap();
    assert_eq!(workflow["on"]["push"], every_push);
    assert_eq!(keys(&workflow["jobs"]), ["codeql"]);

    let job = &workflow["jobs"]["codeql"];
    assert_eq!(keys(job), ["name", "permissions", "runs-on", "steps"]);
    assert_eq!(
        job["permissions"]["security-events"].as_str(),
        Some("write")
    );
    let steps = job["steps"].as_sequence().expect("codeql has steps");
    let actions: Vec<&str> = steps
        .iter()
        .filter_map(|s| s["uses"].as_str()?.split('@').next())
        .collect();
    assert_eq!(
        actions,
        [
            "actions/checkout",
            "github/codeql-action/init",
            "github/codeql-action/analyze"
        ]
    );
    assert_eq!(steps[1]["with"]["languages"].as_str(), Some("actions"));
}
