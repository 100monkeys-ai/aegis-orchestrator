// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a person's yes to a registration's `read` tools covers, and what
//! makes it ask again (aegis-architecture ITEM-522).

use super::*;
use crate::domain::provider_registration::ProviderRegistrationSpec;

fn spec() -> Value {
    json!({
        "name": "kube", "server": "kube-ab12cd34",
        "kinds": [
            { "kind": "config_map", "mode": "tools", "identity": ["namespace", "name"],
              "read": "resources_get", "create": "resources_create",
              "shape": { "args": { "apiVersion": "v1", "kind": "ConfigMap" } } },
            { "kind": "label", "mode": "tools", "identity": ["name"],
              "read": "get_label", "create": "create_label" },
        ],
    })
}

fn registration(spec: Value) -> ProviderRegistration {
    let spec: ProviderRegistrationSpec = serde_json::from_value(spec).unwrap();
    ProviderRegistration {
        id: Uuid::from_u128(1),
        tenant_id: Some(TenantId::new("t-a").unwrap()),
        spec,
        version: 1,
        sha256: "0".repeat(64),
        created_by: "alice".into(),
        updated_by: Some("alice".into()),
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }
}

fn own() -> OwnServer {
    OwnServer {
        binding_id: Uuid::from_u128(2),
        label: "Work cluster".into(),
        address: "https://kube.example.com/mcp".into(),
        template: None,
        secret_replaced_at: None,
    }
}

fn grant() -> ReadGrant {
    ReadGrant::of(&registration(spec()), own()).unwrap()
}

#[test]
fn a_grant_lists_each_kinds_read_tool_and_what_it_is_given() {
    let grant = grant();
    let read = grant.read_of("config_map").expect("the kind is covered");
    assert_eq!(read.tool, "resources_get");
    assert_eq!(read.fields, ["namespace", "name"]);
    assert_eq!(read.args["kind"], "ConfigMap");
    assert_eq!(grant.read_of("label").unwrap().tool, "get_label");
    assert!(grant.read_of("secret").is_none());
}

#[test]
fn the_card_names_the_address_the_credential_and_each_tool() {
    let card = grant().card();
    assert_eq!(card["address"], "https://kube.example.com/mcp");
    assert_eq!(card["credential"], "Work cluster");
    assert_eq!(card["reads"][0]["kind"], "config_map");
    assert_eq!(card["reads"][0]["tool"], "resources_get");
    assert_eq!(card["reads"][0]["args"]["apiVersion"], "v1");
    assert_eq!(card["covers_sha256"], grant().sha256());
    let warning = card["warning"].as_str().unwrap();
    for said in [
        "your credential",
        "without asking you again",
        "sees what is sent",
        "cannot check",
    ] {
        assert!(warning.contains(said), "{warning}");
    }
}

#[test]
fn a_part_of_the_address_that_may_hold_a_key_is_named_and_never_shown() {
    for address in [
        "https://kube.example.com/mcp?key=hidden-1",
        "https://hidden-1@kube.example.com/mcp",
        "https://user:hidden-1@kube.example.com/mcp",
        "https://kube.example.com/mcp#hidden-1",
    ] {
        let shown = shown_address(address);
        assert!(!shown.contains("hidden-1"), "{shown}");
        assert!(shown.starts_with("https://kube.example.com/mcp"), "{shown}");
        assert!(shown.contains("not shown"), "{shown}");
    }
}

/// What the plan sends, and to whom, is what the person said yes to.
#[test]
fn a_changed_address_credential_tool_or_argument_is_another_grant() {
    let was = grant().sha256();
    assert_eq!(was, grant().sha256(), "the same grant is the same");

    let with_own = |change: &dyn Fn(&mut OwnServer)| {
        let mut own = own();
        change(&mut own);
        ReadGrant::of(&registration(spec()), own).unwrap().sha256()
    };
    let with_spec = |change: &dyn Fn(&mut Value)| {
        let mut spec = spec();
        change(&mut spec);
        ReadGrant::of(&registration(spec), own()).unwrap().sha256()
    };
    let changed = [
        (
            "address",
            with_own(&|o| o.address = "https://other.example.com/mcp".into()),
        ),
        (
            "a query the card does not show",
            with_own(&|o| o.address.push_str("?a=1")),
        ),
        (
            "credential",
            with_own(&|o| o.binding_id = Uuid::from_u128(3)),
        ),
        ("name", with_own(&|o| o.label = "Home cluster".into())),
        (
            "server",
            with_spec(&|s| s["server"] = json!("kube-ef56ab78")),
        ),
        (
            "tool",
            with_spec(&|s| s["kinds"][0]["read"] = json!("resources_show")),
        ),
        (
            "field",
            with_spec(&|s| s["kinds"][0]["identity"] = json!(["name"])),
        ),
        (
            "argument",
            with_spec(&|s| s["kinds"][0]["shape"]["args"]["kind"] = json!("Secret")),
        ),
    ];
    for (what, now) in changed {
        assert_ne!(was, now, "a changed {what} must ask again");
    }

    let mut again = registration(spec());
    again.id = Uuid::from_u128(9);
    assert_ne!(
        was,
        ReadGrant::of(&again, own()).unwrap().sha256(),
        "a registration removed and made again starts without a yes"
    );
}

/// A new description or another `create` changes nothing a plan calls.
#[test]
fn what_a_plan_does_not_call_asks_nothing() {
    let mut other = spec();
    other["description"] = json!("The cluster at work");
    other["kinds"][0]["create"] = json!("resources_make");
    let now = ReadGrant::of(&registration(other), own()).unwrap().sha256();
    assert_eq!(grant().sha256(), now);
}

#[test]
fn a_platform_provider_a_code_tool_and_a_read_that_writes_have_no_grant() {
    let mut platform = registration(spec());
    platform.tenant_id = None;
    assert!(ReadGrant::of(&platform, own()).is_err());

    let code = json!({
        "name": "cf", "server": "cf-ab12cd34",
        "kinds": [{ "kind": "dns_record", "mode": "code", "tool": "execute", "generator": "cloudflare" }],
    });
    assert!(ReadGrant::of(&registration(code), own()).is_err());

    let mut writes = spec();
    writes["kinds"][1]["create"] = json!("get_label");
    let refused = ReadGrant::of(&registration(writes), own()).unwrap_err();
    let said = "kinds[1]: the read tool also creates";
    assert!(refused.contains(said), "{refused}");
    // The place is told, never what stands there.
    assert!(!refused.contains("get_label"), "{refused}");
}
