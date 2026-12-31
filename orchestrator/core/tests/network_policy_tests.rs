// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! AEGIS ADR-169 D1, D4 and D5: the network policy a manifest declares, as
//! it is read and refused at registration, narrowed per state, and with its
//! presets expanded.
//!
//! | Clause | Test |
//! |---|---|
//! | D1 the ADR's own example reads | `the_adrs_example_policy_reads` |
//! | D1 rule 1, no block admits nothing | `no_policy_and_an_empty_egress_admit_nothing` |
//! | D1 rule 5, unknown fields | `an_unknown_field_is_refused` |
//! | D1 rule 2, IP literals | `an_ip_literal_is_refused_with_its_sentence` |
//! | D1 rule 3, wildcards | `a_bad_wildcard_is_refused_with_its_sentence`, `a_wildcard_covers_exactly_one_leading_label` |
//! | D1 rule 3, bare `*` | `a_bare_star_is_any_public_host_and_takes_ports_alone` |
//! | D1 rule 3, what a manifest may open | `a_manifests_wildcard_needs_two_labels_after_the_star`, `a_manifest_opens_any_public_host_on_443_and_80_only` |
//! | D1 rule 4, protocols | `a_host_rule_names_one_of_four_protocols` |
//! | D1 rule 5, `paths` | `paths_without_tls_terminate_are_refused` |
//! | D3 terminate is http only | `tls_terminate_is_for_http_only` |
//! | D4 one host per raw TCP port | `two_tcp_rules_on_one_port_with_different_hosts_are_refused` |
//! | D4 no wildcard on a stream | `a_tcp_or_ssh_rule_names_one_host` |
//! | D1 inherit, narrow, never widen | `a_state_inherits_the_workflows_policy_and_may_narrow_it`, `a_state_may_not_widen_the_workflows_policy` |
//! | D4 a child is never wider than its parent | `within_is_what_both_policies_admit`, `within_keeps_nothing_the_outer_policy_does_not_admit`, `within_narrows_a_terminated_rules_paths_and_never_adds_a_credential` |
//! | D5 presets | `a_preset_expands_to_its_exact_hosts_on_443_tls`, `an_unknown_preset_is_refused_naming_it`, `an_operator_preset_replaces_a_built_in_and_may_name_an_address` |

use std::collections::HashMap;

use aegis_orchestrator_core::domain::network_policy::{
    EgressTarget, HostPattern, NetworkPolicy, PresetCatalog, Protocol, TlsMode, BUILT_IN_PRESETS,
};

fn read(yaml: &str) -> Result<NetworkPolicy, String> {
    serde_yaml::from_str::<NetworkPolicy>(yaml).map_err(|e| e.to_string())
}

fn refused(yaml: &str) -> String {
    match read(yaml) {
        Ok(policy) => panic!("the policy was read, not refused: {policy:?}"),
        Err(e) => e,
    }
}

#[test]
fn the_adrs_example_policy_reads() {
    let policy = read(
        r#"
egress:
  - host: carbonforge.dev
    ports: [443]
    protocol: tls
  - host: "*.githubusercontent.com"
    ports: [443]
    protocol: tls
  - host: github.com
    ports: [22]
    protocol: ssh
  - preset: npm
  - host: api.example.com
    ports: [443]
    protocol: http
    tls: terminate
    paths: ["/v1/deploy/"]
peers:
  - service: postgres
    ports: [5432]
"#,
    )
    .expect("the ADR's example policy is refused");
    assert_eq!(policy.egress.len(), 5);
    assert_eq!(
        policy.egress[0].target,
        EgressTarget::Host(HostPattern::Exact("carbonforge.dev".into()))
    );
    assert_eq!(policy.egress[0].protocol, Some(Protocol::Tls));
    assert_eq!(
        policy.egress[1].target,
        EgressTarget::Host(HostPattern::Wildcard("githubusercontent.com".into()))
    );
    assert_eq!(policy.egress[3].target, EgressTarget::Preset("npm".into()));
    assert_eq!(policy.egress[4].tls, TlsMode::Terminate);
    assert_eq!(policy.egress[4].paths[0].prefix, "/v1/deploy/");
    assert_eq!(policy.peers[0].service, "postgres");
    // It writes back as it was read.
    let again = read(&serde_yaml::to_string(&policy).unwrap()).unwrap();
    assert_eq!(again, policy);
}

#[test]
fn no_policy_and_an_empty_egress_admit_nothing() {
    assert!(read("egress: []").unwrap().is_empty());
    assert!(read("{}").unwrap().is_empty());
    assert!(NetworkPolicy::deny_all().is_empty());
    assert!(NetworkPolicy::for_state(None, "BUILD", None)
        .unwrap()
        .is_empty());
}

#[test]
fn an_unknown_field_is_refused() {
    let e = refused("mode: allow\nallowlist: [example.com]\n");
    assert!(e.contains("unknown field `mode`"), "{e}");
    let e = refused(
        "egress:\n  - host: example.com\n    ports: [443]\n    protocol: tls\n    denylist: [x]\n",
    );
    assert!(e.contains("unknown field `denylist`"), "{e}");
}

#[test]
fn an_ip_literal_is_refused_with_its_sentence() {
    for address in ["1.1.1.1", "\"[::1]\"", "\"2606:4700::1111\""] {
        let e = refused(&format!(
            "egress:\n  - host: {address}\n    ports: [443]\n    protocol: tls\n"
        ));
        assert!(
            e.contains("is an address: declare the host's name; the NAL resolves it"),
            "{address}: {e}"
        );
    }
}

#[test]
fn a_bad_wildcard_is_refused_with_its_sentence() {
    for host in [
        "\"*example.com\"",
        "\"a.*.example.com\"",
        "\"*.*.example.com\"",
        "\"**.example.com\"",
    ] {
        let e = refused(&format!(
            "egress:\n  - host: {host}\n    ports: [443]\n    protocol: tls\n"
        ));
        assert!(
            e.contains("a wildcard covers exactly one leading label, as *.example.com"),
            "{host}: {e}"
        );
    }
}

#[test]
fn a_wildcard_covers_exactly_one_leading_label() {
    let wildcard = HostPattern::Wildcard("example.com".into());
    assert!(wildcard.matches("a.example.com"));
    assert!(wildcard.matches("A.Example.COM"));
    assert!(!wildcard.matches("example.com"));
    assert!(!wildcard.matches("a.b.example.com"));
    assert!(!wildcard.matches("aexample.com"));
}

#[test]
fn a_bare_star_is_any_public_host_and_takes_ports_alone() {
    let star = read("egress:\n  - host: \"*\"\n    ports: [443, 80]\n").unwrap();
    let any = read("egress:\n  - any_public_host: true\n    ports: [443, 80]\n").unwrap();
    assert_eq!(star, any);
    assert_eq!(star.egress[0].target, EgressTarget::AnyPublicHost);
    for more in [
        "protocol: tls",
        "tls: terminate",
        "paths: [\"/v1/\"]",
        "inject: {header: Authorization, secret: \"((secret.key#value))\"}",
    ] {
        let e = refused(&format!(
            "egress:\n  - host: \"*\"\n    ports: [443]\n    {more}\n"
        ));
        assert!(e.contains("takes ports and nothing else"), "{more}: {e}");
    }
    let e = refused("egress:\n  - host: \"*\"\n");
    assert!(e.contains("name its ports"), "{e}");
    let e = refused("egress:\n  - any_public_host: true\n");
    assert!(e.contains("name its ports"), "{e}");
    let policy = read("egress:\n  - any_public_host: true\n    ports: [443, 22]\n").unwrap();
    assert_eq!(policy.egress[0].target, EgressTarget::AnyPublicHost);
    assert_eq!(policy.egress[0].ports, vec![22, 443]);
}

/// Asked of a manifest when it is registered, never of a policy being read:
/// a stored one, and a context's `max_egress`, still load.
#[test]
fn a_manifests_wildcard_needs_two_labels_after_the_star() {
    let of = |host: &str| {
        read(&format!(
            "egress:\n  - host: \"{host}\"\n    ports: [443]\n    protocol: tls\n"
        ))
        .unwrap()
        .registration_refusal()
    };
    for host in ["*.com", "*.localhost"] {
        let e = of(host).unwrap_or_else(|| panic!("{host} was admitted"));
        assert!(e.contains(host), "{e}");
        assert!(e.contains("at least two labels after the star"), "{e}");
        assert!(e.contains("write host: \"*\""), "{e}");
    }
    assert_eq!(of("*.example.com"), None);
    assert_eq!(of("example.com"), None);
}

#[test]
fn a_manifest_opens_any_public_host_on_443_and_80_only() {
    let of = |ports: &str| {
        read(&format!(
            "egress:\n  - any_public_host: true\n    ports: {ports}\n"
        ))
        .unwrap()
        .registration_refusal()
    };
    for ports in ["[22]", "[443, 5432]"] {
        let e = of(ports).unwrap_or_else(|| panic!("{ports} was admitted"));
        assert!(e.contains("443 and 80"), "{e}");
        assert!(e.contains("a rule that names its host"), "{e}");
    }
    for ports in ["[443]", "[80]", "[443, 80]"] {
        assert_eq!(of(ports), None, "{ports}");
    }
}

#[test]
fn a_host_rule_names_one_of_four_protocols() {
    let e = refused("egress:\n  - host: example.com\n    ports: [443]\n");
    assert!(
        e.contains("name its protocol: tls, http, tcp or ssh"),
        "{e}"
    );
    let e = refused("egress:\n  - host: example.com\n    ports: [443]\n    protocol: quic\n");
    assert!(e.contains("unknown variant `quic`"), "{e}");
    let e = refused("egress:\n  - host: example.com\n    protocol: tls\n");
    assert!(e.contains("name its ports"), "{e}");
    let e = refused(
        "egress:\n  - host: example.com\n    preset: npm\n    ports: [443]\n    protocol: tls\n",
    );
    assert!(
        e.contains("names exactly one of host, preset or any_public_host"),
        "{e}"
    );
}

#[test]
fn paths_without_tls_terminate_are_refused() {
    let e = refused(
        "egress:\n  - host: api.example.com\n    ports: [443]\n    protocol: http\n    paths: [\"/v1/\"]\n",
    );
    assert!(e.contains("paths need tls: terminate"), "{e}");
}

#[test]
fn tls_terminate_is_for_http_only() {
    let e = refused(
        "egress:\n  - host: api.example.com\n    ports: [443]\n    protocol: tls\n    tls: terminate\n",
    );
    assert!(
        e.contains("tls: terminate serves protocol http only"),
        "{e}"
    );
}

#[test]
fn two_tcp_rules_on_one_port_with_different_hosts_are_refused() {
    let e = refused(
        r#"
egress:
  - host: db-a.example.com
    ports: [5432]
    protocol: tcp
  - host: db-b.example.com
    ports: [5432]
    protocol: tcp
"#,
    );
    assert!(
        e.contains("ports 5432 of db-a.example.com and db-b.example.com: a run reaches one host per raw TCP port; use tls where the client supports it"),
        "{e}"
    );
    // The same host twice, and different hosts on different ports, read.
    read(
        r#"
egress:
  - host: db-a.example.com
    ports: [5432]
    protocol: tcp
  - host: db-a.example.com
    ports: [5432, 6432]
    protocol: tcp
  - host: github.com
    ports: [22]
    protocol: ssh
"#,
    )
    .unwrap();
}

#[test]
fn a_tcp_or_ssh_rule_names_one_host() {
    for protocol in ["tcp", "ssh"] {
        let e = refused(&format!(
            "egress:\n  - host: \"*.example.com\"\n    ports: [22]\n    protocol: {protocol}\n"
        ));
        assert!(
            e.contains("a wildcard has no single host to splice to"),
            "{protocol}: {e}"
        );
    }
}

fn workflow_default() -> NetworkPolicy {
    read(
        r#"
egress:
  - host: "*.example.com"
    ports: [443]
    protocol: tls
  - preset: crates
peers:
  - service: postgres
    ports: [5432]
"#,
    )
    .unwrap()
}

#[test]
fn a_state_inherits_the_workflows_policy_and_may_narrow_it() {
    let workflow = workflow_default();
    assert_eq!(
        NetworkPolicy::for_state(Some(&workflow), "BUILD", None).unwrap(),
        workflow
    );
    let narrower = read(
        "egress:\n  - host: api.example.com\n    ports: [443]\n    protocol: tls\n  - preset: crates\n",
    )
    .unwrap();
    assert_eq!(
        NetworkPolicy::for_state(Some(&workflow), "BUILD", Some(&narrower)).unwrap(),
        narrower
    );
}

#[test]
fn a_state_may_not_widen_the_workflows_policy() {
    let workflow = workflow_default();
    for (state, wider) in [
        (
            "egress:\n  - host: api.other.com\n    ports: [443]\n    protocol: tls\n",
            "api.other.com:443 tls",
        ),
        (
            "egress:\n  - host: api.example.com\n    ports: [443, 8443]\n    protocol: tls\n",
            "api.example.com:443,8443 tls",
        ),
        (
            "egress:\n  - host: a.b.example.com\n    ports: [443]\n    protocol: tls\n",
            "a.b.example.com:443 tls",
        ),
        ("egress:\n  - preset: npm\n", "preset npm"),
        (
            "egress:\n  - any_public_host: true\n    ports: [443]\n",
            "any public host on 443",
        ),
    ] {
        let state = read(state).unwrap();
        let e = NetworkPolicy::for_state(Some(&workflow), "BUILD", Some(&state)).unwrap_err();
        assert!(
            e.contains(&format!(
                "state BUILD's egress rule {wider} is wider than the workflow's spec.network"
            )),
            "{e}"
        );
    }
    let state = read("peers:\n  - service: redis\n    ports: [6379]\n").unwrap();
    let e = NetworkPolicy::for_state(Some(&workflow), "TEST", Some(&state)).unwrap_err();
    assert!(
        e.contains("state TEST's peer rule redis:6379 is wider"),
        "{e}"
    );
}

#[test]
fn a_preset_expands_to_its_exact_hosts_on_443_tls() {
    let policy = read("egress:\n  - preset: npm\n  - preset: pypi\n").unwrap();
    let (expanded, expansions) = policy.expand_presets(&PresetCatalog::built_in()).unwrap();
    let hosts: Vec<String> = expanded
        .egress
        .iter()
        .map(|rule| {
            assert_eq!(rule.ports, vec![443]);
            assert_eq!(rule.protocol, Some(Protocol::Tls));
            assert_eq!(rule.tls, TlsMode::Passthrough);
            match &rule.target {
                EgressTarget::Host(HostPattern::Exact(host)) => host.clone(),
                other => panic!("a preset expanded to {other:?}"),
            }
        })
        .collect();
    assert_eq!(
        hosts,
        vec!["registry.npmjs.org", "pypi.org", "files.pythonhosted.org"]
    );
    assert_eq!(expansions.len(), 2);
    assert_eq!(expansions[0].preset, "npm");
    assert_eq!(expansions[0].hosts, vec!["registry.npmjs.org"]);
    // Every built-in named by ADR-169 D5 is in the catalogue.
    let names: Vec<&str> = BUILT_IN_PRESETS.iter().map(|(n, _)| *n).collect();
    for name in [
        "npm",
        "crates",
        "pypi",
        "go",
        "rubygems",
        "maven",
        "ghcr",
        "docker-hub",
        "apt-debian",
        "apk-alpine",
    ] {
        assert!(names.contains(&name), "built-in preset {name} is missing");
    }
}

/// An Alpine image's /etc/apk/repositories names cdn.alpinelinux.org on newer
/// images, 3.25 among them, and dl-cdn.alpinelinux.org on older ones. With one
/// of them missing, `apk add` is refused on every image that names it.
#[test]
fn the_apk_alpine_preset_admits_the_hosts_of_newer_and_older_images() {
    let policy = read("egress:\n  - preset: apk-alpine\n").unwrap();
    let (expanded, expansions) = policy.expand_presets(&PresetCatalog::built_in()).unwrap();
    assert_eq!(
        expansions[0].hosts,
        vec!["cdn.alpinelinux.org", "dl-cdn.alpinelinux.org"]
    );
    for host in ["cdn.alpinelinux.org", "dl-cdn.alpinelinux.org"] {
        let needed = read(&format!(
            "egress:\n  - host: {host}\n    ports: [443]\n    protocol: tls\n"
        ))
        .unwrap();
        assert!(
            expanded.admits_rule(&needed.egress[0]),
            "apk-alpine does not admit {host}"
        );
    }
}

#[test]
fn within_is_what_both_policies_admit() {
    let child = read(
        r#"
egress:
  - host: "*.example.com"
    ports: [443, 8443]
    protocol: tls
  - host: github.com
    ports: [22]
    protocol: ssh
  - any_public_host: true
    ports: [80, 443]
peers:
  - service: postgres
    ports: [5432, 5433]
"#,
    )
    .unwrap();
    let parent = read(
        r#"
egress:
  - host: api.example.com
    ports: [443]
    protocol: tls
  - host: github.com
    ports: [22]
    protocol: ssh
peers:
  - service: postgres
    ports: [5432]
  - service: redis
    ports: [6379]
"#,
    )
    .unwrap();
    let expected = read(
        r#"
egress:
  - host: api.example.com
    ports: [443]
    protocol: tls
  - host: github.com
    ports: [22]
    protocol: ssh
peers:
  - service: postgres
    ports: [5432]
"#,
    )
    .unwrap();
    let within = child.within(&parent);
    assert_eq!(within, expected);
    // Every rule left is one each side admits.
    for rule in &within.egress {
        assert!(child.admits_rule(rule), "{rule} is wider than the child's");
        assert!(
            parent.admits_rule(rule),
            "{rule} is wider than the parent's"
        );
    }
    assert_eq!(child.within(&child), child);
}

#[test]
fn within_keeps_nothing_the_outer_policy_does_not_admit() {
    let child = read(
        "egress:\n  - host: a.example.com\n    ports: [443]\n    protocol: tls\n  - any_public_host: true\n    ports: [443]\npeers:\n  - service: postgres\n    ports: [5432]\n",
    )
    .unwrap();
    assert_eq!(
        child.within(&NetworkPolicy::deny_all()),
        NetworkPolicy::deny_all()
    );
    assert_eq!(
        NetworkPolicy::deny_all().within(&child),
        NetworkPolicy::deny_all()
    );
    // Another host, another port and another protocol each share nothing.
    for outer in [
        "egress:\n  - host: b.example.com\n    ports: [443]\n    protocol: tls\n",
        "egress:\n  - host: a.example.com\n    ports: [8443]\n    protocol: tls\n",
        "egress:\n  - host: a.example.com\n    ports: [443]\n    protocol: http\n",
    ] {
        let only_host = NetworkPolicy {
            egress: vec![child.egress[0].clone()],
            peers: Vec::new(),
        };
        let left = only_host.within(&read(outer).unwrap());
        assert!(left.is_empty(), "{left:?} is left within {outer}");
    }
}

#[test]
fn within_narrows_a_terminated_rules_paths_and_never_adds_a_credential() {
    let child = read(
        r#"
egress:
  - host: api.example.com
    ports: [443]
    protocol: http
    tls: terminate
    paths: ["GET /v1/", "/v2/"]
    inject:
      header: Authorization
      secret: "((secret.child/api#token))"
"#,
    )
    .unwrap();
    let parent = read(
        r#"
egress:
  - host: api.example.com
    ports: [443]
    protocol: http
    tls: terminate
    paths: ["/v1/deploy/"]
"#,
    )
    .unwrap();
    let within = child.within(&parent);
    assert_eq!(within.egress.len(), 1);
    let paths: Vec<String> = within.egress[0]
        .paths
        .iter()
        .map(|path| path.to_string())
        .collect();
    assert_eq!(paths, vec!["GET /v1/deploy/"]);
    assert_eq!(within.egress[0].inject, None);
    // No path in common is no rule, not a rule with every path.
    let elsewhere = read(
        "egress:\n  - host: api.example.com\n    ports: [443]\n    protocol: http\n    tls: terminate\n    paths: [\"/v3/\"]\n",
    )
    .unwrap();
    assert!(child.within(&elsewhere).is_empty());
}

#[test]
fn an_unknown_preset_is_refused_naming_it() {
    let policy = read("egress:\n  - preset: cocoapods\n").unwrap();
    let e = policy
        .expand_presets(&PresetCatalog::built_in())
        .unwrap_err();
    assert!(
        e.starts_with("preset cocoapods is not one of this node's presets: "),
        "{e}"
    );
}

#[test]
fn an_operator_preset_replaces_a_built_in_and_may_name_an_address() {
    let operator = HashMap::from([
        ("npm".to_string(), vec!["npm.mirror.internal".to_string()]),
        ("artifacts".to_string(), vec!["10.0.0.5".to_string()]),
    ]);
    let catalog = PresetCatalog::with_operator(&operator).unwrap();
    assert_eq!(
        catalog.hosts("npm").unwrap(),
        &[HostPattern::Exact("npm.mirror.internal".into())]
    );
    assert_eq!(
        catalog.hosts("artifacts").unwrap(),
        &[HostPattern::Address("10.0.0.5".parse().unwrap())]
    );
    let e =
        PresetCatalog::with_operator(&HashMap::from([("bad".to_string(), vec!["*".to_string()])]))
            .unwrap_err();
    assert!(e.starts_with("spec.network_layer.presets.bad: "), "{e}");
}
