// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! ADR-157 clauses 32 and 33: what a module becomes, and what an input can
//! never do.

use super::*;
use serde_json::json;

const SITE: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: HostStateModule
metadata: { name: web-site, version: 1.2.0, description: A site behind nginx }
spec:
  input_schema:
    type: object
    properties:
      domain: { type: string }
      port: { type: integer, default: 8080, minimum: 1, maximum: 65535 }
      note: { type: string, default: "", multiline: true }
    required: [domain]
  secrets: [token]
  outputs:
    url: { value: "https://((inputs.domain))" }
    config: { resource: config }
  resources:
    - { id: pkg, kind: package, name: nginx }
    - id: config
      kind: file
      path: /etc/nginx/conf.d/((inputs.domain)).conf
      content: "listen ((inputs.port)); # ((inputs.note)) ((secret.token)) ((facts.hostname))"
    - { id: svc, kind: service, name: nginx, running: true, watch: [config] }
"#;

/// A module `m` 1.0.0 with one string input `x`, a number `n` and the given
/// resources, as flow YAML.
fn module(resources: &str) -> String {
    format!(
        "apiVersion: 100monkeys.ai/v1\nkind: HostStateModule\nmetadata: {{ name: m, version: 1.0.0 }}\nspec:\n  input_schema:\n    type: object\n    properties:\n      x: {{ type: string, default: ok }}\n      n: {{ type: integer, default: 1 }}\n  resources: {resources}\n"
    )
}

fn use_of(text: &str, id: &str, name: &str, version: &str, with: Value) -> Value {
    json!({
        "id": id, "kind": "module", "module": name, "version": version,
        "sha256": module_sha256(text), "with": with,
    })
}

fn site(with: Value) -> Value {
    let mut used = use_of(SITE, "shop", "web-site", "1.2.0", with);
    used["secrets"] = json!({ "token": "shop_token" });
    used
}

fn expand_with(resources: &[Value], published: &[(&str, &str, &str)]) -> Result<Expansion, String> {
    expand(resources, &BTreeMap::new(), &|name, version| {
        published
            .iter()
            .find(|(n, v, _)| *n == name && *v == version)
            .map(|(_, _, text)| text.to_string())
    })
}

fn expand_site(resources: &[Value]) -> Result<Expansion, String> {
    expand_with(resources, &[("web-site", "1.2.0", SITE)])
}

/// The one module `m` with `resources`, used with `with`.
fn expand_m(resources: &str, with: Value) -> Result<Expansion, String> {
    let text = module(resources);
    let used = use_of(&text, "a", "m", "1.0.0", with);
    expand_with(&[used], &[("m", "1.0.0", &text)])
}

/// A pod `p` with `spec`, as the resources of [`module`].
fn pod(spec: &str) -> String {
    format!(
        "\n    - id: p\n      kind: pod\n      name: p\n      user: aegis\n      spec: |\n        {}",
        spec.replace('\n', "\n        ")
    )
}

/// The one command `m` runs, with `x` handed over.
fn expand_run(argv: &str, x: &str) -> Result<Expansion, String> {
    expand_m(
        &format!("[{{ id: c, kind: command, run: {argv}, creates: /x }}]"),
        json!({ "x": x }),
    )
}

fn refused(result: Result<Expansion, String>, words: &str) {
    match result {
        Err(why) => assert!(why.contains(words), "{why:?} does not say {words:?}"),
        Ok(got) => panic!("was not refused: {got:?}"),
    }
}

// Clause 32

#[test]
fn a_module_becomes_ordinary_resources_in_its_place() {
    let before = json!({ "id": "first", "kind": "directory", "path": "/srv" });
    let after = json!({ "id": "last", "kind": "service", "name": "x", "watch": ["((outputs.shop.config))"] });
    let got = expand_site(&[
        before.clone(),
        site(json!({ "domain": "shop.example.com" })),
        after,
    ])
    .unwrap();
    assert_eq!(
        got.resources,
        vec![
            before,
            json!({ "id": "shop/pkg", "kind": "package", "name": "nginx" }),
            json!({
                "id": "shop/config", "kind": "file",
                "path": "/etc/nginx/conf.d/shop.example.com.conf",
                "content": "listen 8080; #  ((secret.shop_token)) ((facts.hostname))",
            }),
            json!({ "id": "shop/svc", "kind": "service", "name": "nginx", "running": true, "watch": ["shop/config"] }),
            json!({ "id": "last", "kind": "service", "name": "x", "watch": ["shop/config"] }),
        ]
    );
    assert_eq!(
        got.modules,
        vec![UsedModule {
            id: "shop".into(),
            name: "web-site".into(),
            version: "1.2.0".into(),
            sha256: module_sha256(SITE),
        }]
    );
}

#[test]
fn a_state_without_a_module_is_left_as_it_is() {
    let many: Vec<Value> = (0..MAX_RESOURCES + 1)
        .map(|i| json!({ "id": format!("d{i}"), "kind": "directory", "path": "/((vars.x))" }))
        .collect();
    let got = expand_with(&many, &[]).unwrap();
    assert_eq!(got.resources, many);
    assert!(got.modules.is_empty());
}

#[test]
fn the_exact_version_and_its_digest_are_needed() {
    let mut used = site(json!({ "domain": "a.example" }));
    used.as_object_mut().unwrap().remove("sha256");
    refused(expand_site(&[used]), &module_sha256(SITE));

    let mut used = site(json!({ "domain": "a.example" }));
    used["sha256"] = json!("0".repeat(64));
    refused(expand_site(&[used]), "is not the version the state names");

    for version in ["latest", "1.2", "^1.2.0", "1.x.0", "01.2.0"] {
        let mut used = site(json!({ "domain": "a.example" }));
        used["version"] = json!(version);
        refused(expand_site(&[used]), "exact version");
    }
    let mut used = site(json!({ "domain": "a.example" }));
    used["version"] = json!("9.9.9");
    refused(expand_site(&[used]), "not found");
}

#[test]
fn inputs_are_checked_against_the_schema() {
    refused(expand_site(&[site(json!({}))]), "needs the input domain");
    refused(
        expand_site(&[site(json!({ "domain": "a", "colour": "red" }))]),
        "has no input colour",
    );
    refused(
        expand_site(&[site(json!({ "domain": "a", "port": 0 }))]),
        "port",
    );
    refused(
        expand_site(&[site(json!({ "domain": "a", "port": "many" }))]),
        "integer",
    );
}

#[test]
fn a_state_s_own_value_can_be_an_input() {
    let vars = BTreeMap::from([("port".to_string(), "9090".to_string())]);
    let used = site(json!({ "domain": "a.example", "port": "((vars.port))" }));
    let got = expand(&[used], &vars, &|_, _| Some(SITE.to_string())).unwrap();
    assert!(got.resources[1]["content"]
        .as_str()
        .unwrap()
        .starts_with("listen 9090;"));
}

#[test]
fn a_module_uses_another_and_an_output_goes_on() {
    let inner = module("[{ id: d, kind: directory, path: \"/srv/((inputs.x))\" }]");
    let outer = format!(
        "apiVersion: 100monkeys.ai/v1\nkind: HostStateModule\nmetadata: {{ name: outer, version: 2.0.0 }}\nspec:\n  resources:\n    - {{ id: in, kind: module, module: m, version: 1.0.0, sha256: {}, with: {{ x: deep }} }}\n",
        module_sha256(&inner)
    );
    let used = use_of(&outer, "o", "outer", "2.0.0", json!({}));
    let got = expand_with(
        &[used],
        &[("m", "1.0.0", &inner), ("outer", "2.0.0", &outer)],
    )
    .unwrap();
    assert_eq!(
        got.resources,
        vec![json!({ "id": "o/in/d", "kind": "directory", "path": "/srv/deep" })]
    );
    let ids: Vec<&str> = got.modules.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, vec!["o", "o/in"]);
}

#[test]
fn the_digest_is_over_every_host_by_name() {
    let one = expand_site(&[site(json!({ "domain": "a.example" }))]).unwrap();
    let two = expand_site(&[site(json!({ "domain": "b.example" }))]).unwrap();
    let of = |hosts: &[(&str, &Expansion)]| {
        expansions_sha256(
            &hosts
                .iter()
                .map(|(h, e)| (h.to_string(), (*e).clone()))
                .collect(),
        )
    };
    let approved = of(&[("node-1", &one)]);
    assert_eq!(approved.len(), 64);
    assert_eq!(approved, of(&[("node-1", &one)]));
    assert_ne!(approved, of(&[("node-1", &one), ("node-2", &one)]));
    assert_ne!(approved, of(&[("node-2", &one)]));
    assert_ne!(approved, of(&[("node-1", &two)]));
}

// Clause 33

#[test]
fn an_input_opens_no_placeholder() {
    refused(
        expand_site(&[site(json!({ "domain": "((facts.hostname))" }))]),
        "((",
    );
    // Not whole either: the author's text and the value together.
    let resources = "[{ id: f, kind: file, path: /a, content: \"(((inputs.x))facts.hostname))\" }]";
    assert!(expand_m(resources, json!({ "x": "(" })).is_err());
    let resources =
        "[{ id: f, kind: file, path: /a, content: \"( ((inputs.x))facts.hostname))\" }]";
    assert!(expand_m(resources, json!({ "x": "((" })).is_err());
}

#[test]
fn an_input_carries_no_secret() {
    refused(
        expand_site(&[site(json!({ "domain": "((secret.db))" }))]),
        "never carries a secret",
    );
    let vars = BTreeMap::from([("d".to_string(), "((secret.db))".to_string())]);
    let used = site(json!({ "domain": "((vars.d))" }));
    assert!(expand(&[used], &vars, &|_, _| Some(SITE.to_string())).is_err());

    // Only by name, and only one the module asks for.
    let mut used = site(json!({ "domain": "a" }));
    used["secrets"] = json!({});
    refused(expand_site(&[used]), "asks for the secret token");
    let mut used = site(json!({ "domain": "a" }));
    used["secrets"] = json!({ "token": "t", "other": "o" });
    refused(expand_site(&[used]), "does not ask for the secret other");
}

#[test]
fn an_input_is_one_line_unless_its_schema_allows_several() {
    for value in [
        "a\nExecStart=/bin/x",
        "a\rb",
        "a\u{0}",
        "a\u{2028}b",
        "a\u{85}b",
    ] {
        refused(expand_site(&[site(json!({ "domain": value }))]), "one line");
    }
    assert!(expand_site(&[site(json!({ "domain": "a", "note": "one\ntwo" }))]).is_ok());
    refused(
        expand_site(&[site(json!({ "domain": "a", "note": "one\u{1b}[0m" }))]),
        "control character",
    );
}

#[test]
fn an_input_is_never_program_text() {
    let guard = "creates: /x";
    // A shell line.
    refused(
        expand_m(
            &format!("[{{ id: c, kind: command, run: \"echo ((inputs.x))\", {guard} }}]"),
            json!({}),
        ),
        "list of words",
    );
    // The words of a shell or an interpreter, by any name or path.
    for argv in [
        r#"["sh", "-c", "((inputs.x))"]"#,
        r#"["/usr/bin/python3.12", "-c", "((inputs.x))"]"#,
        r#"["sudo", "bash", "-c", "echo ((inputs.x))"]"#,
        r#"["((inputs.x))", "a"]"#,
    ] {
        refused(
            expand_m(
                &format!("[{{ id: c, kind: command, run: {argv}, {guard} }}]"),
                json!({}),
            ),
            "program",
        );
    }
    // An input that is itself the name of a shell.
    refused(
        expand_m(
            &format!(
                r#"[{{ id: c, kind: command, run: ["nice", "((inputs.x))", "-c", "id"], {guard} }}]"#
            ),
            json!({ "x": "sh" }),
        ),
        "program",
    );
    // An option where the author wrote a word.
    refused(
        expand_m(
            &format!(r#"[{{ id: c, kind: command, run: ["touch", "((inputs.x))"], {guard} }}]"#),
            json!({ "x": "--reference=/etc/shadow" }),
        ),
        "option",
    );
    // The guards are run too.
    refused(
        expand_m(
            r#"[{ id: c, kind: command, run: ["true"], unless: "test ((inputs.x))" }]"#,
            json!({}),
        ),
        "list of words",
    );
    let got = expand_m(
        &format!(r#"[{{ id: c, kind: command, run: ["touch", "/srv/((inputs.x))", "((inputs.n))"], {guard} }}]"#),
        json!({ "x": "a b; id" }),
    )
    .unwrap();
    assert_eq!(
        got.resources[0]["run"],
        json!(["touch", "/srv/a b; id", "1"])
    );
}

#[test]
fn an_input_adds_nothing_to_a_pod() {
    let text = pod("kind: Pod\nspec:\n  hostNetwork: false\n  containers:\n    - image: ((inputs.x))\n      args: [\"--port\", \"((inputs.n))\"]");
    let got = expand_m(&text, json!({ "x": "{ a: b }, privileged: true" })).unwrap();
    let spec: Value = serde_yaml::from_str(got.resources[0]["spec"].as_str().unwrap()).unwrap();
    assert_eq!(
        spec["spec"],
        json!({
            "hostNetwork": false,
            "containers": [{ "image": "{ a: b }, privileged: true", "args": ["--port", "1"] }],
        })
    );
    refused(
        expand_m(
            &pod("kind: Pod\nspec:\n  containers:\n    - command: [\"sh\", \"-c\"]\n      args: [\"((inputs.x))\"]"),
            json!({}),
        ),
        "program",
    );
}

#[test]
fn an_input_leaves_no_folder_in_a_pod() {
    for field in [
        r#"hostPath: { path: "/srv/((inputs.x))" }"#,
        r#"mountPath: "/srv/((inputs.x))""#,
        r#"subPath: "((inputs.x))""#,
        r#"args: ["--config", "/etc/((inputs.x))"]"#,
        r#"args: ["--volume=/srv:((inputs.x))"]"#,
    ] {
        let text = pod(&format!("kind: Pod\nspec:\n  a:\n    {field}"));
        refused(expand_m(&text, json!({ "x": "../etc" })), "\"..\"");
        assert!(
            expand_m(&text, json!({ "x": "site..d/conf" })).is_ok(),
            "{field}"
        );
    }
    // The author's own text, with no input in it, is the author's.
    let text = pod("kind: Pod\nspec:\n  workingDir: /a/../b\n  image: \"((inputs.x))\"");
    assert!(expand_m(&text, json!({ "x": "a" })).is_ok());
}

#[test]
fn an_input_is_no_word_of_a_program_that_starts_another() {
    for argv in [
        r#"["sudo", "((inputs.x))"]"#,
        r#"["doas", "((inputs.x))"]"#,
        r#"["/usr/bin/timeout", "5", "((inputs.x))"]"#,
        r#"["nice", "((inputs.x))"]"#,
        r#"["nohup", "((inputs.x))"]"#,
        r#"["setsid", "((inputs.x))"]"#,
        r#"["chroot", "/srv", "((inputs.x))"]"#,
        r#"["nsenter", "-t", "1", "((inputs.x))"]"#,
        r#"["systemd-run", "((inputs.x))"]"#,
        r#"["podman", "exec", "web", "((inputs.x))"]"#,
        r#"["docker", "run", "web", "((inputs.x))"]"#,
        r#"["csh", "((inputs.x))"]"#,
        r#"["tcsh", "((inputs.x))"]"#,
        r#"["mksh", "((inputs.x))"]"#,
        r#"["rbash", "((inputs.x))"]"#,
        r#"["find", "/srv", "-name", "((inputs.x))"]"#,
        r#"["psql", "((inputs.x))"]"#,
        r#"["mysql", "((inputs.x))"]"#,
        r#"["sqlite3", "/srv/a.db", "((inputs.x))"]"#,
    ] {
        refused(expand_run(argv, "id"), "program");
    }
    // Podman itself starts nothing an input names.
    assert!(expand_run(r#"["podman", "pull", "((inputs.x))"]"#, "quay.io/a/b:1").is_ok());
    // Unless the input is the word that makes it do so.
    refused(
        expand_run(r#"["podman", "((inputs.x))", "web", "id"]"#, "exec"),
        "program",
    );
}

#[test]
fn an_input_does_not_follow_an_option_that_takes_a_program() {
    for argv in [
        r#"["ctl", "-c", "((inputs.x))"]"#,
        r#"["ctl", "-e", "((inputs.x))"]"#,
        r#"["ctl", "-lc", "((inputs.x))"]"#,
        r#"["ctl", "--command", "((inputs.x))"]"#,
        r#"["ctl", "--eval", "((inputs.x))"]"#,
        r#"["ctl", "-exec", "((inputs.x))"]"#,
        // Anywhere after it, and in the same word.
        r#"["ctl", "-c", "id", "--to", "((inputs.x))"]"#,
        r#"["ctl", "--command=id", "((inputs.x))"]"#,
        r#"["ctl", "--eval=((inputs.x))"]"#,
        r#"["ctl", "-c((inputs.x))"]"#,
        // Nor is it the option.
        r#"["ctl", "-((inputs.x))"]"#,
    ] {
        refused(expand_run(argv, "id"), "program");
    }
    for argv in [
        r#"["ctl", "--config", "((inputs.x))"]"#,
        r#"["ctl", "-config=((inputs.x))"]"#,
        r#"["ctl", "((inputs.x))", "-c", "id"]"#,
    ] {
        assert!(expand_run(argv, "id").is_ok(), "{argv}");
    }
    // A container's image can start a shell that the pod does not name.
    for container in [
        r#"args: ["-c", "((inputs.x))"]"#,
        r#"{ command: ["/app", "--eval"], args: ["((inputs.x))"] }"#,
        r#"args: ["((inputs.x))"]"#,
    ] {
        let text = pod(&format!("kind: Pod\nspec:\n  a:\n    {container}"));
        refused(expand_m(&text, json!({ "x": "id" })), "program");
    }
    let text = pod("kind: Pod\nspec:\n  a: { command: [/app], args: [\"((inputs.x))\"] }");
    assert!(expand_m(&text, json!({ "x": "id" })).is_ok());
}

#[test]
fn a_secret_stays_one_text_of_a_pod_that_an_input_goes_into() {
    let spec = "kind: Pod\nspec:\n  image: ((inputs.x))\n  env:\n    - { name: A, value: \"((secret.db))\" }\n    - name: B\n      value: ((secret.db))\n    - name: C\n      value: \"a\\u0085b\"\n---\nkind: ConfigMap";
    let text = module(&pod(spec)).replace("  resources:", "  secrets: [db]\n  resources:");
    let mut used = use_of(&text, "a", "m", "1.0.0", json!({ "x": "web" }));
    used["secrets"] = json!({ "db": "shop_db" });
    let got = expand_with(&[used], &[("m", "1.0.0", &text)]).unwrap();
    let written = got.resources[0]["spec"].as_str().unwrap();
    for value in [
        "a #b",
        "a: b",
        "- a",
        "{ a",
        "12",
        "true",
        "a\nprivileged: true",
    ] {
        let filled = written.replace("((secret.shop_db))", value);
        let documents: Vec<Value> = serde_yaml::Deserializer::from_str(&filled)
            .map(|document| Value::deserialize(document).unwrap())
            .collect();
        // YAML reads a line's end inside quotes as a space.
        let value = value.replace('\n', " ");
        assert_eq!(
            documents,
            vec![
                json!({
                    "kind": "Pod",
                    "spec": {
                        "image": "web",
                        "env": [
                            { "name": "A", "value": value },
                            { "name": "B", "value": value },
                            { "name": "C", "value": "a\u{85}b" },
                        ],
                    },
                }),
                json!({ "kind": "ConfigMap" }),
            ]
        );
    }
}

#[test]
fn an_input_leaves_neither_its_path_nor_its_word() {
    refused(
        expand_m(
            "[{ id: f, kind: file, path: \"/srv/((inputs.x))\", content: a }]",
            json!({ "x": "../etc/cron.d/x" }),
        ),
        "..",
    );
    refused(
        expand_m(
            "[{ id: u, kind: user, name: \"((inputs.x))\" }]",
            json!({ "x": "--root=/x" }),
        ),
        "option",
    );
    refused(
        expand_m(
            "[{ id: w, kind: firewall, rule: \"allow ((inputs.x))\" }]",
            json!({ "x": "22 from any" }),
        ),
        "one word",
    );
}

#[test]
fn an_input_chooses_neither_kind_nor_id() {
    for resources in [
        "[{ id: a, kind: \"((inputs.x))\", path: /a }]",
        "[{ id: \"((inputs.x))\", kind: directory, path: /a }]",
        "[{ id: a, kind: directory, path: /a, \"((inputs.x))\": b }]",
    ] {
        assert!(ModuleManifest::parse(&module(resources))
            .unwrap_err()
            .iter()
            .any(|p| p.contains("inputs") || p.contains("written out")));
    }
}

#[test]
fn an_output_holds_nothing_of_a_secret() {
    let text = SITE.replace("https://((inputs.domain))", "((secret.token))");
    assert!(ModuleManifest::parse(&text)
        .unwrap_err()
        .iter()
        .any(|p| p.contains("outputs.url") && p.contains("secret")));
}

#[test]
fn an_id_that_is_there_already_is_refused() {
    let by_hand = json!({ "id": "shop/config", "kind": "directory", "path": "/x" });
    let used = site(json!({ "domain": "a" }));
    refused(expand_site(&[by_hand.clone(), used.clone()]), "shop/config");
    refused(expand_site(&[used, by_hand]), "shop/config");
}

#[test]
fn a_circle_is_refused() {
    let text = module(&format!(
        "[{{ id: again, kind: module, module: m, version: 1.0.0, sha256: \"{}\" }}]",
        "0".repeat(64)
    ));
    let used = use_of(&text, "a", "m", "1.0.0", json!({}));
    refused(expand_with(&[used], &[("m", "1.0.0", &text)]), "circle");
}

/// `levels` modules, each using the one before `width` times.
fn tower(levels: usize, width: usize, leaf: &str) -> (Value, Vec<(String, String)>) {
    let mut published: Vec<(String, String)> = Vec::new();
    for level in 0..levels {
        let name = format!("t{level}");
        let resources = match published.last() {
            None => leaf.to_string(),
            Some((below, text)) => {
                let uses: Vec<String> = (0..width)
                    .map(|i| {
                        format!(
                            "{{ id: u{i}, kind: module, module: {below}, version: 1.0.0, sha256: {} }}",
                            module_sha256(text)
                        )
                    })
                    .collect();
                format!("[{}]", uses.join(", "))
            }
        };
        let text = module(&resources).replace("name: m,", &format!("name: {name},"));
        published.push((name, text));
    }
    let (name, text) = published.last().unwrap().clone();
    (use_of(&text, "top", &name, "1.0.0", json!({})), published)
}

fn expand_tower(tower: (Value, Vec<(String, String)>)) -> Result<Expansion, String> {
    let (used, published) = tower;
    expand(&[used], &BTreeMap::new(), &|name, _| {
        published
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, text)| text.clone())
    })
}

#[test]
fn the_result_has_limits() {
    let leaf = "[{ id: d, kind: directory, path: /d }]";
    assert!(expand_tower(tower(MAX_DEPTH, 1, leaf)).is_ok());
    refused(expand_tower(tower(MAX_DEPTH + 1, 1, leaf)), "deep");
    // 9 to the 4th is far over the highest number of resources.
    refused(expand_tower(tower(MAX_DEPTH, 9, leaf)), "500 resources");
    let big = format!(
        "[{{ id: f, kind: file, path: /f, content: \"{}\" }}]",
        "a".repeat(200 * 1024)
    );
    refused(expand_tower(tower(2, 9, &big)), "1 MiB");
}

#[test]
fn a_module_is_read_once_however_often_it_is_used() {
    let text = module("[{ id: d, kind: directory, path: \"/((inputs.x))\" }]");
    let uses: Vec<Value> = (0..20)
        .map(|i| use_of(&text, &format!("u{i}"), "m", "1.0.0", json!({})))
        .collect();
    let read = std::cell::Cell::new(0);
    let got = expand(&uses, &BTreeMap::new(), &|_, _| {
        read.set(read.get() + 1);
        Some(text.clone())
    })
    .unwrap();
    assert_eq!((got.resources.len(), read.get()), (20, 1));

    // Each use still names the digest.
    let mut other = uses[1].clone();
    other["sha256"] = json!("0".repeat(64));
    refused(
        expand_with(&[uses[0].clone(), other], &[("m", "1.0.0", &text)]),
        "is not the version the state names",
    );
}

#[test]
fn what_reading_a_module_costs_has_limits() {
    let with_pattern = |pattern: &str| {
        let domain = format!("domain: {{ type: string, pattern: '{pattern}' }}");
        ModuleManifest::parse(&SITE.replace("domain: { type: string }", &domain))
    };
    assert!(with_pattern("^[a-z0-9.-]{1,63}$").is_ok());
    let why = with_pattern(r"\w{20}").unwrap_err().join("; ");
    assert!(why.contains("domain: pattern"), "{why}");

    let with_inputs = |count: usize| {
        let more: String = (0..count)
            .map(|i| format!("      i{i}: {{ type: string, default: a }}\n"))
            .collect();
        ModuleManifest::parse(
            &SITE.replace("    properties:\n", &format!("    properties:\n{more}")),
        )
    };
    // SITE has three of its own.
    assert!(with_inputs(61).is_ok());
    let why = with_inputs(62).unwrap_err().join("; ");
    assert!(why.contains("at most 64 inputs"), "{why}");

    let published: Vec<(String, String)> = (0..33)
        .map(|i| {
            let text = module("[{ id: d, kind: directory, path: /d }]");
            let name = format!("n{i}");
            let text = text.replace("name: m,", &format!("name: {name},"));
            (name, text)
        })
        .collect();
    let uses: Vec<Value> = published
        .iter()
        .map(|(name, text)| use_of(text, name, name, "1.0.0", json!({})))
        .collect();
    let all: Vec<(&str, &str, &str)> = published
        .iter()
        .map(|(name, text)| (name.as_str(), "1.0.0", text.as_str()))
        .collect();
    assert!(expand_with(&uses[..32], &all).is_ok());
    refused(expand_with(&uses, &all), "32 different modules");
}
