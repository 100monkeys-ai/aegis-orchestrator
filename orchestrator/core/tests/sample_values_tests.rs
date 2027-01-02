// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The samples in this tree's code and tests use invented values: host names
//! nobody runs, addresses of the documentation ranges (192.0.2.0/24,
//! 198.51.100.0/24, 203.0.113.0/24) or of a private range, and made-up
//! account, zone and tenant ids.

use std::net::Ipv4Addr;
use std::path::Path;

/// What else may stand in a source file: an address that is somebody else's
/// and published, one just outside a reserved range where a test counts on
/// it, and a section number of an RFC that only looks like an address.
const ALLOWED: &[&str] = &[
    "1.1.1.1",
    "1.2.3.4",
    "5.6.7.8",
    "8.8.8.8",
    "93.184.215.14",
    "93.184.215.20",
    "93.184.216.34",
    "100.63.255.255",
    "100.128.0.1",
    "140.82.112.3",
    "142.250.115.108",
    "169.253.255.255",
    "172.15.255.255",
    "172.32.0.1",
    "3.1.2.1",
    "3.1.3.7",
    "3.8.7.4",
];

/// Host names samples do not use, when a number follows. Written in halves,
/// so that this file does not hold them.
const HOSTS: &[&str] = &[concat!("nuclear", "-vm-"), concat!("aegis", "-node-")];

/// Private ranges samples do not use, in halves too.
const RANGES: &[&str] = &[concat!("10.", "121."), concat!("10.", "110.")];

/// The first eight characters of ids samples do not use, in halves too. A
/// sample that needs an id makes one up, such as
/// `t-3f2a9c1e-7b4d-4e8a-9c5f-1d2e3f4a5b6c` for a team's tenant.
const IDS: &[&str] = &[
    concat!("7f69", "6bea"),
    concat!("cb72", "aa21"),
    concat!("e8f7", "0fdb"),
    concat!("465f", "a94f"),
    concat!("d7f8", "1700"),
];

fn is_public(address: Ipv4Addr) -> bool {
    let [a, b, c, _] = address.octets();
    !(a == 0
        || a >= 240
        || address.is_loopback()
        || address.is_private()
        || address.is_link_local()
        || address.is_documentation()
        || address.is_multicast()
        || (a == 100 && (64..128).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (18..20).contains(&b)))
}

/// Every value in `text` that is no example value, `allowed` left out.
fn real_values(text: &str, allowed: &[&str]) -> Vec<String> {
    let mut found = Vec::new();
    for host in HOSTS {
        for (at, _) in text.match_indices(host) {
            let rest = &text[at + host.len()..];
            if rest.starts_with(|c: char| c.is_ascii_digit()) {
                found.push(format!("a host name, {host}..."));
            }
        }
    }
    let lower = text.to_ascii_lowercase();
    for id in IDS {
        if lower.contains(id) {
            found.push(format!("an id, {id}..."));
        }
    }
    for word in text.split(|c: char| !c.is_ascii_digit() && c != '.') {
        let word = word.trim_matches('.');
        if RANGES.iter().any(|range| word.starts_with(range)) {
            found.push(format!("a private address, {word}"));
        }
        if let Ok(address) = word.parse::<Ipv4Addr>() {
            if is_public(address) && !allowed.contains(&word) {
                found.push(format!("a public address, {word}"));
            }
        }
    }
    found
}

#[test]
fn the_check_tells_an_example_from_a_public_address() {
    for example in [
        "192.0.2.10",
        "198.51.100.7",
        "203.0.113.9",
        "10.0.0.1",
        "127.0.0.1",
    ] {
        assert!(real_values(example, &[]).is_empty(), "{example}");
    }
    assert_eq!(real_values("address: 8.8.8.8, x", &[]).len(), 1);
    assert!(real_values("address: 8.8.8.8, x", ALLOWED).is_empty());
    for host in HOSTS {
        assert_eq!(real_values(&format!("{host}1"), &[]).len(), 1);
        assert!(real_values(&format!("{host}config"), &[]).is_empty());
    }
    for range in RANGES {
        assert_eq!(real_values(&format!("{range}0.9:50056"), &[]).len(), 1);
    }
}

#[test]
fn the_check_tells_a_made_up_id_from_one_in_use() {
    for example in [
        "account_id: 0a1b2c3d4e5f60718293a4b5c6d7e8f9",
        "t-3f2a9c1e-7b4d-4e8a-9c5f-1d2e3f4a5b6c",
        "u-a1b2c3d4e5f64a7b8c9d0e1f2a3b4c5d",
    ] {
        assert!(real_values(example, &[]).is_empty(), "{example}");
    }
    for id in IDS {
        for sample in [
            format!("t-{id}-0000-4000-8000-000000000000"),
            format!("stripe-{id}.create_charge"),
            id.to_ascii_uppercase(),
        ] {
            assert_eq!(real_values(&sample, &[]).len(), 1, "{sample}");
        }
    }
}

#[test]
fn samples_in_source_files_use_example_values() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = 0;
    let mut found = Vec::new();
    for top in ["cli", "orchestrator", "sdks"] {
        let entries = walkdir::WalkDir::new(root.join(top))
            .into_iter()
            .filter_entry(|entry| entry.file_name() != "target");
        for entry in entries {
            let path = entry.expect("a readable directory").into_path();
            if path.extension().is_none_or(|ext| ext != "rs") {
                continue;
            }
            files += 1;
            let text = std::fs::read_to_string(&path).expect("a readable source file");
            for value in real_values(&text, ALLOWED) {
                found.push(format!("{}: {value}", path.display()));
            }
        }
    }
    assert!(files > 100, "only {files} source files were read");
    assert!(
        found.is_empty(),
        "use example values (192.0.2.0/24, example.com, a made-up id):\n{}",
        found.join("\n")
    );
}

/// The provider state samples name no public address at all, not even a
/// published one: they stand for what a person declares.
#[test]
fn provider_state_samples_use_reserved_addresses_only() {
    let text = include_str!("../src/domain/provider_state.rs");
    let found = real_values(text, &[]);
    assert!(found.is_empty(), "{found:?}");
}
