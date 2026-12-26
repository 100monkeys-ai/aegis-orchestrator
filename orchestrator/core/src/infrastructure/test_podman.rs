// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a test that needs our servers' Podman does on an older one. The
//! integration tests include this file by its path.

/// Whether `version`, as Podman names it, is 4 or later. On an older one the
/// test is skipped, but fails where `AEGIS_TEST_PODMAN` is set, as CI sets it:
/// a skipped test counts as passed.
pub(crate) fn podman_4(test: &str, version: Option<String>) -> bool {
    let required = std::env::var_os("AEGIS_TEST_PODMAN").is_some();
    at_least_4(test, version.as_deref(), required)
}

fn at_least_4(test: &str, version: Option<&str>, required: bool) -> bool {
    let version = version.unwrap_or_else(|| panic!("{test}: the engine names no version"));
    let major: u32 = version
        .split('.')
        .next()
        .and_then(|major| major.parse().ok())
        .unwrap_or_else(|| panic!("{test}: the engine's version {version}"));
    if major >= 4 {
        return true;
    }
    assert!(
        !required,
        "{test}: AEGIS_TEST_PODMAN is set and Podman {version} is older than 4"
    );
    eprintln!("SKIPPED {test}: Podman {version} is older than 4. This test proved nothing.");
    false
}

#[cfg(test)]
mod tests {
    use super::at_least_4;

    #[test]
    fn a_podman_of_4_or_later_runs_the_test() {
        for version in ["4.9.3", "5.0.0-dev", "10.1.0"] {
            assert!(at_least_4("t", Some(version), true), "{version}");
        }
    }

    #[test]
    fn an_older_podman_skips_the_test_where_none_is_required() {
        assert!(!at_least_4("t", Some("3.4.4"), false));
    }

    #[test]
    #[should_panic(expected = "AEGIS_TEST_PODMAN is set and Podman 3.4.4 is older than 4")]
    fn an_older_podman_fails_the_test_where_podman_is_required() {
        at_least_4("t", Some("3.4.4"), true);
    }
}
