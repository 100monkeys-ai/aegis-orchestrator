use super::*;
use crate::domain::provider_registration::{ProviderCall, ProviderRegistrationSpec};
use crate::domain::provider_state::ProviderStateManifest;

fn registration() -> Value {
    json!({
        "name": "hosting", "connection": "hosting",
        "kinds": [{
            "kind": "group", "mode": "tools", "api": "5b0f7a52-3c1d-4e6f-8a9b-0c1d2e3f4a5b",
            "identity": ["owner", "name"],
            "find": { "list": "groups/list", "items": "groups", "by": "name", "id": "id", "as": "group_id" },
            "pages": { "page": "page" },
            "read": "groups/get", "update": "groups/update",
            "shape": { "object": {
                "name": { "$field": "name" },
                "limits": { "flows": { "$field": "flows" } },
                "rules": { "$field": "rules" },
            } },
            "sets": [
                { "field": "flows" },
                { "field": "rules", "by": "type" },
                {
                    "field": "projects", "read": "groups/projects", "by": "name", "id": "id",
                    "resolve": { "operation": "projects/get", "args": { "project": { "$entry": true } } },
                    "write": "groups/set-projects", "argument": "project_ids",
                },
            ],
        }],
    })
}

fn problems(registration: Value) -> Vec<String> {
    serde_json::from_value::<ProviderRegistrationSpec>(registration)
        .expect("a registration")
        .problems()
}

fn state(fields: &str) -> Result<ToolConverge, Vec<String>> {
    let spec: ProviderRegistrationSpec = serde_json::from_value(registration()).unwrap();
    let yaml = format!("apiVersion: 100monkeys.ai/v1\nkind: ProviderState\nmetadata: {{ name: s }}\nspec:\n  provider: hosting\n  resources:\n    - {{ id: g, kind: group, owner: acme, name: deploy{fields} }}\n");
    let manifest = ProviderStateManifest::parse(&yaml, Some(&spec))?;
    match manifest.calls(&spec, true).remove(0).1 {
        ProviderCall::Converge(converge) => Ok(converge),
        other => panic!("expected a converge call, got {other:?}"),
    }
}

#[test]
fn the_rules_for_lists_are_checked_when_a_registration_is_stored() {
    assert_eq!(problems(registration()), Vec::<String>::new());
    for (at, value, needle) in [
        ("/find/by", json!("title"), "find.by"),
        ("/find/as", json!("owner"), "find.as"),
        ("/find/list", json!("groups list"), "find.list"),
        ("/shape/absent", json!({ "status": 404 }), "whole list"),
        ("/pages/page", json!(""), "pages.page"),
        ("/pages/total", json!(""), "pages.total"),
        // Its projects are answered as the list alone, with no place for one.
        ("/pages/total", json!("total_count"), "items"),
        ("/sets/0/field", json!("colour"), "not placed"),
        ("/sets/1/field", json!("flows"), "named once"),
        (
            "/sets/2/field",
            json!("rules"),
            "placed by shape.object too",
        ),
        ("/sets/2/argument", Value::Null, "together"),
        ("/sets/2/resolve/args", json!({}), "given the entry"),
        ("/sets/2/write", json!("groups/get"), "is no read"),
    ] {
        let mut bad = registration();
        let (parent, key) = at.rsplit_once('/').unwrap();
        let parent = bad["kinds"][0].pointer_mut(parent).unwrap();
        match key.parse::<usize>() {
            Ok(i) => parent[i] = value,
            Err(_) => parent[key] = value,
        }
        let p = problems(bad);
        assert!(p.iter().any(|x| x.contains(needle)), "{at}: {p:?}");
    }
    for (args, needle) in [
        (json!({ "page": 2 }), "find.args"),
        (json!({ "owner": "other" }), "find.args"),
        (json!({ "group_id": 7 }), "find.args"),
        (json!({ "": 7 }), "find.args"),
        (json!({ "inherited": [1] }), "find.args"),
    ] {
        let mut bad = registration();
        bad["kinds"][0]["find"]["args"] = args.clone();
        let p = problems(bad);
        assert!(p.iter().any(|x| x.contains(needle)), "{args}: {p:?}");
    }
    let mut fixed = registration();
    fixed["kinds"][0]["find"]["args"] = json!({ "inherited": false });
    assert_eq!(problems(fixed), Vec::<String>::new());
    let mut counted = registration();
    counted["kinds"][0]["pages"]["total"] = json!("total_count");
    counted["kinds"][0]["sets"][2]["items"] = json!("projects");
    assert_eq!(problems(counted), Vec::<String>::new());
    let mut on_a_server = registration();
    on_a_server["server"] = json!("hosting");
    on_a_server["kinds"][0]
        .as_object_mut()
        .unwrap()
        .remove("api");
    let p = problems(on_a_server);
    assert!(p.iter().any(|x| x.contains("kind with an api")), "{p:?}");
}

/// A list that is read as if it were whole, and is not, says that something is
/// absent that is there. So a kind says which it is, and no name in it is one
/// that nothing reads.
#[test]
fn a_kind_says_how_its_lists_are_answered_and_no_name_in_it_is_unknown() {
    let kind = |change: fn(&mut Map<String, Value>)| {
        let mut changed = registration();
        change(changed["kinds"][0].as_object_mut().unwrap());
        problems(changed)
    };
    let misspelt = kind(|kind| {
        let pages = kind.remove("pages").unwrap();
        kind.insert("page".into(), pages);
    });
    assert!(
        misspelt.iter().any(|x| x.contains("\"page\"")),
        "{misspelt:?}"
    );
    let forgotten = kind(|kind| {
        kind.remove("pages");
    });
    assert!(
        forgotten.iter().any(|x| x.contains("whole_lists")),
        "{forgotten:?}"
    );
    let whole = kind(|kind| {
        kind.remove("pages");
        kind.insert("whole_lists".into(), json!(true));
    });
    assert_eq!(whole, Vec::<String>::new());
    let both = kind(|kind| {
        kind.insert("whole_lists".into(), json!(true));
    });
    assert!(both.iter().any(|x| x.contains("whole_lists")), "{both:?}");
    let of_nothing = kind(|kind| {
        for name in ["find", "pages", "sets"] {
            kind.remove(name);
        }
        kind.insert("whole_lists".into(), json!(true));
    });
    assert!(
        of_nothing.iter().any(|x| x.contains("whole_lists")),
        "{of_nothing:?}"
    );
}

#[test]
fn a_set_with_calls_of_its_own_is_no_field_of_the_object() {
    let converge = state(", projects: [web, docs]").unwrap();
    assert_eq!(converge.declared, json!({ "name": "deploy" }));
    assert_eq!(converge.lists.sets[0].names, ["web", "docs"]);
    assert!(state("").unwrap().lists.sets.is_empty());
    assert!(state(", projects: []").unwrap().lists.sets[0]
        .names
        .is_empty());
    for (bad, needle) in [
        (", projects: web", "list of names"),
        (", projects: [web, web]", "twice: entries 1 and 2"),
        (", projects: [7]", "list of names"),
        (", flows: a", "must be a list"),
    ] {
        let p = state(bad).unwrap_err();
        assert!(p.iter().any(|x| x.contains(needle)), "{bad}: {p:?}");
        assert!(!p.iter().any(|x| x.contains("web")), "{bad}: {p:?}");
    }
}

/// What names the object need not be placed in it; any other field must be.
#[test]
fn a_field_that_names_the_object_need_not_be_placed() {
    let converge = state("").unwrap();
    assert_eq!(
        converge.identity,
        json!({ "owner": "acme", "name": "deploy" })
    );
    assert_eq!(converge.declared, json!({ "name": "deploy" }));
    let p = state(", colour: red").unwrap_err();
    assert!(
        p.iter()
            .any(|x| x.contains("a field its kind does not take")),
        "{p:?}"
    );
}

#[test]
fn a_set_is_compared_without_order_and_names_what_differs() {
    let converge = state(", flows: [a, b], rules: [{ type: x, n: 1 }, { type: y }]").unwrap();
    // A field the provider adds to an entry is no difference.
    let same = json!({ "name": "deploy", "limits": { "flows": ["b", "a"] },
        "rules": [{ "type": "y", "n": 4 }, { "type": "x", "n": 1 }] });
    assert!(converge.compare(&same).is_empty());
    let other = json!({ "name": "deploy", "limits": { "flows": ["a", "a"] },
        "rules": [{ "type": "x", "n": 2 }, { "type": "z" }] });
    let said = converge.compare(&other).would().join("; ");
    for part in [
        "limits.flows: add b and remove a",
        "rules: add y and remove z and change x",
    ] {
        assert!(said.contains(part), "{part}: {said}");
    }
}

/// A workflow's branch stands at the end of its name.
#[test]
fn a_long_name_shows_how_it_begins_and_how_it_ends() {
    let end = "deploy.yml@refs/heads/main";
    for (name, quoted) in [
        (format!("acme/{}/{end}", "a".repeat(200)), true),
        (format!("acme/{}/main", "a".repeat(200)), false),
    ] {
        let shown = entry_name(&json!(name), None);
        assert!(shown.trim_matches('"').starts_with("acme/aaa"), "{shown}");
        assert!(shown.contains("(cut)"), "{shown}");
        assert!(shown.trim_matches('"').ends_with("/main"), "{shown}");
        assert_eq!(shown.ends_with(&format!("{end}\"")), quoted, "{shown}");
        assert!(shown.chars().count() < 120, "{shown}");
    }
    // One that fits stands whole.
    let fits = "a".repeat(100);
    assert_eq!(entry_name(&json!(fits), None), fits);
}

#[test]
fn a_declared_field_the_answer_lacks_is_unseen_and_never_equal() {
    let converge = state(", flows: [a], rules: []").unwrap();
    let compared = converge.compare(&json!({ "name": "deploy", "limits": {} }));
    assert!(compared.differs.is_empty() && compared.sets.is_empty());
    let paths: Vec<String> = compared.unseen.iter().map(|(p, _)| p.join(".")).collect();
    assert_eq!(paths, ["limits.flows", "rules"]);
    // One that is there and holds nothing is a difference.
    let null = json!({ "name": "deploy", "limits": { "flows": null }, "rules": [] });
    let compared = converge.compare(&null);
    assert_eq!(compared.fields(), ["limits.flows"]);
    assert!(compared.unseen.is_empty());
    let said = compared.would().join("; ");
    assert!(said.contains("limits.flows from null to [\"a\"]"), "{said}");
}

/// What is declared replaces what is there, so what the state does not name
/// inside of it goes, and at its top too where the write is of the whole
/// object.
#[test]
fn what_a_write_leaves_out_is_named_with_its_value() {
    let converge = state(", flows: [a], rules: [{ type: x }]").unwrap();
    let have = json!({
        "id": 2, "name": "deploy", "note": "kept by hand", "nothing": null,
        "limits": { "flows": ["b"], "most": 3 },
        "rules": [{ "type": "y" }, { "type": "x", "parameters": { "reviews": 1 } }],
    });
    let names = |whole: bool| {
        let mut names: Vec<String> = converge
            .left_out(&have, whole)
            .into_iter()
            .map(|(path, _)| path.join("."))
            .collect();
        names.sort();
        names
    };
    assert_eq!(names(false), ["limits.most", "rules.x.parameters"]);
    assert_eq!(names(true), ["limits.most", "note", "rules.x.parameters"]);
}

/// Twelve entries are held and eleven are declared: the twelfth goes, and
/// what is said of the list begins where the two differ.
#[test]
fn an_entry_a_write_drops_from_a_list_is_named() {
    let check =
        |n: usize| json!({ "context": format!("a check with a rather long name, number {n:02}") });
    let held: Vec<Value> = (0..12).map(check).collect();
    let declared: Vec<Value> = (0..12).filter(|n| *n != 8).map(check).collect();
    let rules =
        |checks: Vec<Value>| json!([{ "type": "checks", "parameters": { "required": checks } }]);
    let converge = state(&format!(", rules: {}", rules(declared))).unwrap();
    let have = json!({ "name": "deploy", "rules": rules(held) });
    let dropped: Vec<Value> = converge
        .left_out(&have, false)
        .into_iter()
        .map(|(_, value)| value)
        .collect();
    assert_eq!(dropped, [check(8)]);
    let said = converge.compare(&have).would().join("; ");
    assert!(said.contains("number 08"), "{said}");
}

/// Through a workspace's own registration nothing is looked at before the
/// first yes, and the card says what that may cost.
#[test]
fn a_card_whose_object_was_not_looked_at_says_that_fields_may_go() {
    let call = ProviderCall::Converge(state(", flows: [a]").unwrap()).not_checked();
    let ProviderCall::NotChecked(said) = call else {
        panic!("it is not checked");
    };
    assert!(said.contains("may drop fields"), "{said}");
}

/// The words of a refusal end where their quotes do, and stand on one line.
#[test]
fn the_words_of_an_answer_stay_inside_of_their_quotes() {
    let said = crate::domain::provider_api::ApiAnswer {
        status: 403,
        body: None,
        message: "no\u{202e}\n\"; would delete nothing".into(),
    }
    .refusal();
    assert!(
        said.contains("403") && said.contains("would delete nothing"),
        "{said}"
    );
    assert!(
        !said.contains('\n') && !said.contains('\u{202e}'),
        "{said:?}"
    );
    assert_eq!(said.matches('"').count(), 2, "{said}");
}

#[test]
fn an_id_is_a_whole_number_or_a_short_word() {
    for good in [json!(7), json!("a-B_9")] {
        assert_eq!(found_id(Some(&good)), Ok(good.clone()));
    }
    for bad in [
        json!(1.5),
        json!(""),
        json!("1/../2"),
        json!("x".repeat(65)),
        json!(true),
        Value::Null,
    ] {
        assert!(found_id(Some(&bad)).is_err(), "{bad}");
    }
    assert!(found_id(None).is_err());
}
