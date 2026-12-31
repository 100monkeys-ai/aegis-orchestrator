// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
use super::fault_sentence;

#[test]
fn a_fault_is_told_by_its_request_id_alone() {
    let said = fault_sentence("a git operation", &"mount of /var/lib/aegis failed");
    assert!(said.contains("report request id "), "{said}");
    assert!(!said.contains("/var/lib"), "{said}");
}
