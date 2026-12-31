// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a plan says of a new version beside the one last applied, from the
//! two manifests alone.

use super::*;
use serde_json::json;

fn spec(resources: Value) -> HostStateSpec {
    serde_json::from_value(json!({
        "target": "All",
        "vars": { "port": "8080" },
        "secrets": { "db": "api/db#password" },
        "resources": resources,
    }))
    .unwrap()
}

#[test]
fn a_new_version_is_told_line_by_line_and_a_secret_by_its_name() {
    let before = spec(json!([
        { "id": "env", "kind": "file", "path": "/etc/a.env", "content": "A=1\nDB=((secret.db))\nPORT=80\n" },
        { "id": "same", "kind": "package", "name": "chrony" },
        { "id": "gone", "kind": "package", "name": "ntp" },
    ]));
    let now = spec(json!([
        { "id": "env", "kind": "file", "path": "/etc/b.env", "content": "A=1\nX=((secret.db))\nPORT=((vars.port))\n" },
        { "id": "same", "kind": "package", "name": "chrony" },
        { "id": "new", "kind": "file", "path": "/etc/n", "content": "one\ntwo\n" },
    ]));
    assert_eq!(
        compared(Some(&before), &now),
        [
            json!({ "id": "env", "kind": "file", "change": "changed", "changes": [
                { "what": "line", "field": "content", "name": "2", "change": "removed", "from": "DB=[secret api/db#password]" },
                { "what": "line", "field": "content", "name": "3", "change": "removed", "from": "PORT=80" },
                { "what": "line", "field": "content", "name": "2", "change": "added", "to": "X=[secret api/db#password]" },
                { "what": "line", "field": "content", "name": "3", "change": "added", "to": "PORT=8080" },
                { "what": "path", "change": "changed", "from": "/etc/a.env", "to": "/etc/b.env" },
            ]}),
            json!({ "id": "new", "kind": "file", "change": "added", "changes": [
                { "what": "line", "field": "content", "name": "1", "change": "added", "to": "one" },
                { "what": "line", "field": "content", "name": "2", "change": "added", "to": "two" },
                { "what": "path", "change": "added", "to": "/etc/n" },
            ]}),
            json!({ "id": "gone", "kind": "package", "change": "removed", "changes": [
                { "what": "name", "change": "removed", "from": "ntp" },
            ]}),
        ]
    );
}

#[test]
fn a_line_put_in_moves_none_of_the_others() {
    let of = |content: &str| {
        spec(json!([{ "id": "f", "kind": "file", "path": "/etc/f", "content": content }]))
    };
    let told = compared(Some(&of("a\nb\nc\n")), &of("a\nnew\nb\nc\n"));
    assert_eq!(told.len(), 1);
    assert_eq!(
        told[0]["changes"],
        json!([{ "what": "line", "field": "content", "name": "2", "change": "added", "to": "new" }])
    );
    assert!(compared(Some(&of("a\n")), &of("a\n")).is_empty());
}

#[test]
fn a_state_never_applied_is_all_new() {
    let now = spec(json!([{ "id": "p", "kind": "package", "name": "chrony" }]));
    let told = compared(None, &now);
    assert_eq!(told[0]["change"], "added");
}
