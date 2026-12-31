// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A host passes over a field it does not know in silence, so a state may
//! name only the fields in the core's table (ADR-157 E6). Every field that a
//! resource reads on the host must be there.

use aegis_orchestrator_core::domain::host_state::fields::is_a_field;

const HOST: &[&str] = &[
    include_str!("../src/daemon/edge_host.rs"),
    include_str!("../src/daemon/edge_host_report.rs"),
    include_str!("../src/daemon/edge_pod.rs"),
];

#[test]
fn every_field_a_resource_reads_is_one_a_state_may_name() {
    let mut seen = 0;
    for code in HOST {
        let code = code.split("#[cfg(test)]").next().unwrap();
        // One line, so that a call broken over several reads as one.
        let code = code.split_whitespace().collect::<Vec<_>>().join(" ");
        let code = code.replace(" .", ".");
        // `strings(r, "…")` ends as `s(r, "…")` does.
        for call in ["s(r, \"", " r.get(\"", "(r.get(\""] {
            for rest in code.split(call).skip(1) {
                let name = rest.split('"').next().unwrap();
                // What the core adds for the host; no state may name it.
                if name == "report" {
                    continue;
                }
                seen += 1;
                assert!(
                    is_a_field(name),
                    "a resource reads {name}, which no state may name: \
                     add it to the kind's fields in host_state/fields.rs"
                );
            }
        }
    }
    assert!(
        seen > 40,
        "only {seen} reads found: this test no longer sees them"
    );
}

#[test]
fn a_state_may_not_name_what_the_core_adds() {
    assert!(!is_a_field("report"));
}
