// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! AEGIS ADR-169 D2, D3, D4 and D7: the network layer's decision core, as
//! every frontend asks it.
//!
//! | Clause | Test |
//! |---|---|
//! | D2 a rule outside the ceiling is refused, naming rule and context | `a_rule_outside_the_contexts_ceiling_is_refused_naming_both` |
//! | D2 any_public_host and terminate need the context's leave | `any_public_host_and_tls_terminate_need_the_contexts_leave` |
//! | D2 no ceiling admits nothing | `a_context_with_no_network_admits_no_egress` |
//! | D3 SNI routes, missing or mismatched SNI and ECH are denied | `tls_is_admitted_by_sni_and_refused_without_it_or_with_ech`, `an_sni_that_differs_from_the_connect_target_is_denied` |
//! | D4 a stream port reaches its one host | `a_stream_port_reaches_the_one_host_its_rule_names` |
//! | D7 names the policy admits | `the_runs_dns_answers_only_the_names_the_policy_admits` |
//! | D7 refused ranges | `private_loopback_link_local_cgnat_multicast_and_reserved_answers_are_refused` |
//! | D7 internal_hosts | `an_internal_host_the_operator_lists_may_resolve_privately` |
//! | D7 internal_hosts and own_addresses | `a_wildcard_reaches_no_internal_host_and_no_address_of_the_operators_own` |
//! | D3 the exact rule first | `a_rule_naming_the_host_decides_before_a_wildcard`, `a_wider_rule_admits_no_stream_a_rule_naming_the_host_does_not` |
//! | D7 rebinding | `a_connection_dials_the_address_it_pinned_and_a_rebound_name_is_refused` |

use std::net::IpAddr;

use aegis_orchestrator_core::domain::network_decision::{
    forbidden_range, pin_address, AnyPublicHostGrant, ConnectTarget, Decision, DenyReason,
    Destination, InternalHosts, NetworkCeiling, NetworkDecision,
};
use aegis_orchestrator_core::domain::network_policy::{NetworkPolicy, Protocol};

fn policy(yaml: &str) -> NetworkPolicy {
    serde_yaml::from_str(yaml).unwrap()
}

fn ceiling(yaml: &str) -> NetworkCeiling {
    serde_yaml::from_str(yaml).unwrap()
}

fn tls(sni: Option<&str>, port: u16) -> ConnectTarget {
    ConnectTarget::Tls {
        port,
        sni: sni.map(str::to_string),
        ech: false,
        connect_host: None,
    }
}

fn denied(decision: Decision) -> DenyReason {
    match decision {
        Decision::Deny { reason, .. } => reason,
        allowed => panic!("the connection was admitted: {allowed:?}"),
    }
}

fn ci_policy() -> NetworkPolicy {
    policy(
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
  - host: db.example.com
    ports: [5432]
    protocol: tcp
"#,
    )
}

#[test]
fn a_rule_outside_the_contexts_ceiling_is_refused_naming_both() {
    let bound = ceiling(
        r#"
max_egress:
  - host: "*.example.com"
    ports: [443]
    protocol: tls
"#,
    );
    let inside =
        policy("egress:\n  - host: api.example.com\n    ports: [443]\n    protocol: tls\n");
    assert_eq!(
        bound
            .bound("zaru-pro", AnyPublicHostGrant::None, &inside)
            .unwrap(),
        inside
    );
    let outside =
        policy("egress:\n  - host: carbonforge.dev\n    ports: [443]\n    protocol: tls\n");
    let e = bound
        .bound("zaru-pro", AnyPublicHostGrant::None, &outside)
        .unwrap_err();
    assert_eq!(
        e,
        "egress rule carbonforge.dev:443 tls is outside security context zaru-pro's network ceiling: no rule of its max_egress admits it"
    );
}

#[test]
fn any_public_host_and_tls_terminate_need_the_contexts_leave() {
    let any = ceiling("max_egress: any\n");
    let wide = policy("egress:\n  - any_public_host: true\n    ports: [443, 22]\n");
    let e = any
        .bound("zaru-free", AnyPublicHostGrant::None, &wide)
        .unwrap_err();
    assert!(
        e.ends_with("it does not allow any_public_host for this workflow"),
        "{e}"
    );
    let terminated = policy(
        "egress:\n  - host: api.example.com\n    ports: [443]\n    protocol: http\n    tls: terminate\n",
    );
    let e = any
        .bound("zaru-free", AnyPublicHostGrant::None, &terminated)
        .unwrap_err();
    assert!(e.ends_with("it does not allow tls: terminate"), "{e}");
    let leave =
        ceiling("max_egress: any\nallow_any_public_host: true\nallow_tls_terminate: true\n");
    leave
        .bound("aegis-system-ci", AnyPublicHostGrant::None, &wide)
        .unwrap();
    leave
        .bound("aegis-system-ci", AnyPublicHostGrant::None, &terminated)
        .unwrap();
    let e = serde_yaml::from_str::<NetworkCeiling>("max_egress: all\n").unwrap_err();
    assert!(
        e.to_string()
            .contains("max_egress is a list of egress rules or `any`"),
        "{e}"
    );
}

#[test]
fn any_public_host_is_admitted_where_a_grant_pairs_the_context_with_the_workflow() {
    // AEGIS ADR-169, Update of 2026-12-19 on where the grants live: a row
    // of network_any_public_host_grants admits it for its workflow alone.
    let no_leave = ceiling("max_egress: any\n");
    let wide = policy("egress:\n  - any_public_host: true\n    ports: [443]\n");
    no_leave
        .bound("zaru-pro", AnyPublicHostGrant::Granted, &wide)
        .unwrap();
    let e = no_leave
        .bound("zaru-pro", AnyPublicHostGrant::None, &wide)
        .unwrap_err();
    assert_eq!(
        e,
        "egress rule any public host on 443 is outside security context zaru-pro's network ceiling: it does not allow any_public_host for this workflow"
    );
}

#[test]
fn a_context_with_no_network_admits_no_egress() {
    let none = NetworkCeiling::default();
    let e = none
        .bound("zaru-free", AnyPublicHostGrant::None, &ci_policy())
        .unwrap_err();
    assert!(
        e.contains("outside security context zaru-free's network ceiling"),
        "{e}"
    );
    none.bound(
        "zaru-free",
        AnyPublicHostGrant::None,
        &NetworkPolicy::deny_all(),
    )
    .unwrap();
}

#[test]
fn tls_is_admitted_by_sni_and_refused_without_it_or_with_ech() {
    let p = ci_policy();
    match p.decide(&tls(Some("carbonforge.dev"), 443)) {
        Decision::Allow {
            host,
            port,
            protocol,
            rule,
            ..
        } => {
            assert_eq!(host, Destination::Name("carbonforge.dev".into()));
            assert_eq!(port, 443);
            assert_eq!(protocol, Some(Protocol::Tls));
            assert_eq!(rule, "carbonforge.dev:443 tls");
        }
        denied => panic!("{denied:?}"),
    }
    assert!(matches!(
        p.decide(&tls(Some("raw.githubusercontent.com"), 443)),
        Decision::Allow { .. }
    ));
    assert_eq!(
        denied(p.decide(&tls(Some("example.org"), 443))),
        DenyReason::NotInPolicy
    );
    assert_eq!(
        denied(p.decide(&tls(Some("carbonforge.dev"), 8443))),
        DenyReason::NotInPolicy
    );
    assert_eq!(denied(p.decide(&tls(None, 443))), DenyReason::NoSni);
    let ech = ConnectTarget::Tls {
        port: 443,
        sni: Some("carbonforge.dev".into()),
        ech: true,
        connect_host: None,
    };
    assert_eq!(denied(p.decide(&ech)), DenyReason::Ech);
    // A tls rule does not admit plain HTTP to the same host.
    assert_eq!(
        denied(p.decide(&ConnectTarget::Http {
            host: "carbonforge.dev".into(),
            port: 443
        })),
        DenyReason::NotInPolicy
    );
}

#[test]
fn an_sni_that_differs_from_the_connect_target_is_denied() {
    let p = ci_policy();
    let mismatch = ConnectTarget::Tls {
        port: 443,
        sni: Some("carbonforge.dev".into()),
        ech: false,
        connect_host: Some("evil.example.org".into()),
    };
    assert_eq!(denied(p.decide(&mismatch)), DenyReason::SniMismatch);
    let matching = ConnectTarget::Tls {
        port: 443,
        sni: Some("carbonforge.dev".into()),
        ech: false,
        connect_host: Some("CarbonForge.dev".into()),
    };
    assert!(matches!(p.decide(&matching), Decision::Allow { .. }));
}

#[test]
fn a_stream_port_reaches_the_one_host_its_rule_names() {
    let p = ci_policy();
    match p.decide(&ConnectTarget::Stream { port: 5432 }) {
        Decision::Allow { host, protocol, .. } => {
            assert_eq!(host, Destination::Name("db.example.com".into()));
            assert_eq!(protocol, Some(Protocol::Tcp));
        }
        denied => panic!("{denied:?}"),
    }
    match p.decide(&ConnectTarget::Stream { port: 22 }) {
        Decision::Allow { host, protocol, .. } => {
            assert_eq!(host, Destination::Name("github.com".into()));
            assert_eq!(protocol, Some(Protocol::Ssh));
        }
        denied => panic!("{denied:?}"),
    }
    assert_eq!(
        denied(p.decide(&ConnectTarget::Stream { port: 3306 })),
        DenyReason::NotInPolicy
    );
    assert_eq!(
        denied(NetworkPolicy::deny_all().decide(&ConnectTarget::Stream { port: 22 })),
        DenyReason::NotInPolicy
    );
}

#[test]
fn the_runs_dns_answers_only_the_names_the_policy_admits() {
    let p = ci_policy();
    for name in [
        "carbonforge.dev",
        "CARBONFORGE.dev.",
        "objects.githubusercontent.com",
        "github.com",
        "db.example.com",
    ] {
        assert!(p.admits_name(name), "{name}");
    }
    for name in [
        "example.com",
        "githubusercontent.com",
        "a.b.githubusercontent.com",
    ] {
        assert!(!p.admits_name(name), "{name}");
    }
    assert!(!NetworkPolicy::deny_all().admits_name("carbonforge.dev"));
    let any = policy("egress:\n  - any_public_host: true\n    ports: [443]\n");
    assert!(any.admits_name("anything.example"));
}

#[test]
fn private_loopback_link_local_cgnat_multicast_and_reserved_answers_are_refused() {
    for (address, range) in [
        ("10.1.2.3", "private"),
        ("172.16.0.1", "private"),
        ("192.168.1.1", "private"),
        ("127.0.0.1", "loopback"),
        ("169.254.169.254", "link-local"),
        ("100.64.0.1", "CGNAT"),
        ("224.0.0.1", "multicast"),
        ("0.0.0.0", "reserved"),
        ("240.0.0.1", "reserved"),
        ("255.255.255.255", "reserved"),
        ("::1", "loopback"),
        ("fd00::1", "private"),
        ("fe80::1", "link-local"),
        ("ff02::1", "multicast"),
        ("::ffff:10.0.0.1", "private"),
        ("::ffff:169.254.169.254", "link-local"),
        ("64:ff9b::a9fe:a9fe", "link-local"),
        ("2001:db8::1", "reserved"),
        ("2002:5db8:d70e::1", "reserved"),
        ("2001:0:5db8:d70e::1", "reserved"),
    ] {
        let a: IpAddr = address.parse().unwrap();
        assert_eq!(forbidden_range(a), Some(range), "{address}");
        assert_eq!(
            pin_address("evil.example", &[a], &InternalHosts::default(), true),
            Err(DenyReason::PrivateAddress),
            "{address}"
        );
    }
    for address in [
        "1.1.1.1",
        "93.184.215.14",
        "2606:4700:4700::1111",
        "2001:4860:4860::8888",
    ] {
        assert_eq!(forbidden_range(address.parse().unwrap()), None, "{address}");
    }
}

#[test]
fn an_internal_host_the_operator_lists_may_resolve_privately() {
    let internal = InternalHosts::new(["registry.internal"]);
    let a: IpAddr = "10.0.0.5".parse().unwrap();
    assert_eq!(
        pin_address("Registry.Internal.", &[a], &internal, true),
        Ok(a)
    );
    assert_eq!(
        pin_address("other.internal", &[a], &internal, true),
        Err(DenyReason::PrivateAddress)
    );
    assert_eq!(
        pin_address("nothing.example", &[], &internal, true),
        Err(DenyReason::NotResolved)
    );
}

#[test]
fn a_wildcard_reaches_no_internal_host_and_no_address_of_the_operators_own() {
    let own: IpAddr = "93.184.215.20".parse().unwrap();
    let other: IpAddr = "93.184.215.14".parse().unwrap();
    let private: IpAddr = "10.0.0.5".parse().unwrap();
    let hosts = InternalHosts::new(["registry.internal"]).with_own_addresses([own]);

    assert_eq!(
        pin_address("www.example.org", &[own], &hosts, false),
        Err(DenyReason::OwnAddress)
    );
    // The same address written as IPv6 is the same address.
    for written in ["::ffff:93.184.215.20", "64:ff9b::5db8:d714"] {
        assert_eq!(
            pin_address(
                "www.example.org",
                &[written.parse().unwrap()],
                &hosts,
                false
            ),
            Err(DenyReason::OwnAddress),
            "{written}"
        );
    }
    assert_eq!(
        pin_address("www.example.org", &[own, other], &hosts, false),
        Ok(other)
    );
    assert_eq!(
        pin_address("registry.internal", &[private], &hosts, false),
        Err(DenyReason::PrivateAddress)
    );
    // A rule that names the host reaches both.
    assert_eq!(
        pin_address("www.example.org", &[own], &hosts, true),
        Ok(own)
    );
    assert_eq!(
        pin_address("registry.internal", &[private], &hosts, true),
        Ok(private)
    );
}

#[test]
fn a_rule_naming_the_host_decides_before_a_wildcard() {
    let p = policy(
        r#"
egress:
  - host: "*"
    ports: [443]
  - host: "*.example.com"
    ports: [443]
    protocol: tls
  - host: api.example.com
    ports: [443]
    protocol: tls
"#,
    );
    let admitted = |name: &str| match p.decide(&tls(Some(name), 443)) {
        Decision::Allow { rule, by_name, .. } => (rule, by_name),
        denied => panic!("{denied:?}"),
    };
    assert_eq!(
        admitted("api.example.com"),
        ("api.example.com:443 tls".to_string(), true)
    );
    assert!(!admitted("www.example.com").1);
    assert!(!admitted("example.org").1);
}

#[test]
fn a_wider_rule_admits_no_stream_a_rule_naming_the_host_does_not() {
    let p = policy(
        r#"
egress:
  - host: "*"
    ports: [443, 80]
  - host: api.example.com
    ports: [443]
    protocol: http
    tls: terminate
"#,
    );
    let connect = |host: &str, port: u16| {
        p.decide(&ConnectTarget::Connect {
            host: host.to_string(),
            port,
        })
    };
    assert_eq!(
        denied(connect("api.example.com", 443)),
        DenyReason::NotInPolicy
    );
    assert_eq!(
        denied(p.decide(&ConnectTarget::Http {
            host: "api.example.com".to_string(),
            port: 443,
        })),
        DenyReason::NotInPolicy
    );
    // The TLS stream the rule is for, a port it does not cover, and any
    // other host are admitted.
    for admitted in [
        p.decide(&tls(Some("api.example.com"), 443)),
        connect("api.example.com", 80),
        connect("example.org", 443),
    ] {
        assert!(matches!(admitted, Decision::Allow { .. }), "{admitted:?}");
    }
}

#[test]
fn a_connection_dials_the_address_it_pinned_and_a_rebound_name_is_refused() {
    let none = InternalHosts::default();
    let public: IpAddr = "93.184.215.14".parse().unwrap();
    let private: IpAddr = "10.0.0.9".parse().unwrap();
    // A mixed answer pins the public address and never the private one.
    assert_eq!(
        pin_address("rebind.example", &[private, public], &none, true),
        Ok(public)
    );
    // Rebound to a private address on the next resolution: refused.
    assert_eq!(
        pin_address("rebind.example", &[private], &none, true),
        Err(DenyReason::PrivateAddress)
    );
}
