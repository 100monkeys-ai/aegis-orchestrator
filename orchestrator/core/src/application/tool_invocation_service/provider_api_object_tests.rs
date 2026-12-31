//! Objects an API names by a number of its own, found by their names, and
//! lists it replaces whole (AEGIS ADR-157, Update of 2026-12-30, R5 to R8),
//! against a provider that keeps what is written to it.

use super::*;

const GROUP: &str = "apiVersion: 100monkeys.ai/v1\nkind: ProviderState\nmetadata: { name: sites }\nspec:\n  provider: hosting\n  resources:\n    - { id: group, kind: group, owner: acme, name: deploy, flows: [b, a], projects: [docs, web] }\n";

/// A group is found by its name and written by its number; its projects are a
/// list of their own, declared by name and written by number.
fn groups() -> Value {
    json!({
        "name": PROVIDER, "connection": PROVIDER,
        "kinds": [{
            "kind": "group", "mode": "tools", "api": API, "identity": ["owner", "name"],
            "find": { "list": "groups/list", "items": "groups", "by": "name", "id": "id", "as": "group_id" },
            "pages": { "page": "page", "size": "per_page" },
            "read": "groups/get", "create": "groups/create", "update": "groups/update",
            "shape": { "object": {
                "name": { "$field": "name" }, "visible": "selected", "flows": { "$field": "flows" },
            } },
            "sets": [
                { "field": "flows" },
                {
                    "field": "projects", "read": "groups/projects", "items": "projects",
                    "by": "name", "id": "id",
                    "resolve": {
                        "operation": "projects/get",
                        "args": { "owner": { "$field": "owner" }, "project": { "$entry": true } },
                    },
                    "write": "groups/set-projects", "argument": "project_ids", "in_create": true,
                },
            ],
        }],
    })
}

#[derive(Default)]
pub(super) struct Kept {
    pub(super) groups: Vec<Value>,
    pub(super) projects: Vec<Value>,
    /// The operation that answers a 500; of the list, only its second page.
    down: Option<&'static str>,
    /// The list never ends.
    endless: bool,
    /// Nor do the names in it.
    long_names: bool,
    /// The field whose new value an update answers well and does not keep.
    deaf: Option<&'static str>,
    /// How many projects it says a group has, where that is not how many it
    /// lists.
    counted: Option<u64>,
    /// The first group goes away once the first page of the list was read.
    shrinks: bool,
}

fn project(name: &str) -> Option<Value> {
    let id = match name {
        "web" => 5,
        "docs" => 6,
        "old" => 7,
        _ => return None,
    };
    Some(json!({ "id": id, "name": name }))
}

impl Kept {
    /// The group `deploy` on the second page, differing in its flows and its
    /// projects from what is declared.
    pub(super) fn drifted() -> Self {
        Self {
            groups: vec![
                json!({ "id": 1, "name": "other" }),
                json!({ "id": 2, "name": "deploy", "visible": "selected", "flows": ["a", "c"] }),
            ],
            projects: vec![project("old").unwrap(), project("web").unwrap()],
            ..Self::default()
        }
    }

    fn answer(&mut self, operation: &str, args: &Value) -> (u32, Option<Value>) {
        let page = args["page"].as_u64().unwrap_or(1) as usize;
        if self.down == Some(operation) && (operation != "groups/list" || page == 2) {
            return (500, None);
        }
        let at = self
            .groups
            .iter()
            .position(|group| group["id"] == args["group_id"]);
        match operation {
            "groups/list" if self.endless => {
                let name = "another".repeat(if self.long_names { 10_000 } else { 1 });
                let one = json!([{ "id": 100 + page, "name": name }]);
                (200, Some(json!({ "groups": one })))
            }
            "groups/list" => {
                let one: Vec<&Value> = self.groups.iter().skip(page - 1).take(1).collect();
                let count = self.groups.len();
                let answer = json!({ "groups": one, "total_count": count });
                if self.shrinks && page == 1 {
                    self.groups.remove(0);
                }
                (200, Some(answer))
            }
            "groups/get" => match at {
                Some(at) => (200, Some(self.groups[at].clone())),
                None => (404, None),
            },
            "groups/create" => {
                let mut group = args.clone();
                group["id"] = json!(40);
                self.projects = Self::by_id(&args["project_ids"]);
                self.groups.push(group.clone());
                (201, Some(group))
            }
            "groups/update" => {
                let group = &mut self.groups[at.expect("the group")];
                for (field, value) in args.as_object().unwrap() {
                    if self.deaf != Some(field.as_str()) {
                        group[field] = value.clone();
                    }
                }
                (200, Some(group.clone()))
            }
            "groups/projects" => {
                let all = if page == 1 {
                    self.projects.clone()
                } else {
                    vec![]
                };
                let count = self.counted.unwrap_or(self.projects.len() as u64);
                (200, Some(json!({ "projects": all, "total_count": count })))
            }
            "groups/set-projects" => {
                self.projects = Self::by_id(&args["project_ids"]);
                (204, None)
            }
            "projects/get" => match project(args["project"].as_str().unwrap()) {
                Some(project) => (200, Some(project)),
                None => (404, None),
            },
            other => panic!("no operation {other}"),
        }
    }

    fn by_id(ids: &Value) -> Vec<Value> {
        let all = ["web", "docs", "old"].map(|name| project(name).unwrap());
        let ids = ids.as_array().expect("the numbers");
        all.into_iter()
            .filter(|project| ids.contains(&project["id"]))
            .collect()
    }
}

pub(super) type Shared = Arc<StdMutex<Kept>>;

/// A node with that provider, the state saved and a connection chosen.
pub(super) async fn node(kept: Kept, registration: Value, state: &str) -> (Hosting, Shared) {
    let kept: Shared = Arc::new(StdMutex::new(kept));
    let stub = StubGateway::new(vec![], Answer::Result("{}".into()));
    let keeper = kept.clone();
    *stub.api.lock().unwrap() = StubApi {
        provider: PROVIDER.into(),
        operations: [
            ("groups/list", "GET", vec!["owner"]),
            ("groups/get", "GET", vec!["owner", "group_id"]),
            ("groups/create", "POST", vec!["owner"]),
            ("groups/update", "PATCH", vec!["owner", "group_id"]),
            ("groups/projects", "GET", vec!["owner", "group_id"]),
            ("groups/set-projects", "PUT", vec!["owner", "group_id"]),
            ("projects/get", "GET", vec!["owner", "project"]),
        ]
        .into_iter()
        .map(|(id, method, path)| ApiOperation {
            operation_id: id.into(),
            method: method.into(),
            path_parameters: path.into_iter().map(str::to_string).collect(),
        })
        .collect(),
        keeper: Some(Arc::new(move |call: &PbCallApiOperationRequest| {
            let args = serde_json::from_str(&call.parameters_json).unwrap();
            keeper.lock().unwrap().answer(&call.operation_id, &args)
        })),
        ..StubApi::default()
    };
    let t = Hosting::with_state(stub, registration, state).await;
    let chosen = t.connect(USER, "chosen-value").await;
    t.h.choose(PROVIDER, chosen);
    (t, kept)
}

/// The node over the usual registration and state.
pub(super) async fn group_node(kept: Kept) -> (Hosting, Shared) {
    node(kept, groups(), GROUP).await
}

/// Every call that may write: its operation and what it was given.
pub(super) fn writes(t: &Hosting) -> Vec<(String, Value)> {
    t.calls()
        .into_iter()
        .filter(|call| !call.read_only)
        .map(|call| {
            let args = serde_json::from_str(&call.parameters_json).unwrap();
            (call.operation_id, args)
        })
        .collect()
}

fn said(report: &Value) -> &str {
    report["resources"][0]["diff"].as_str().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_object_is_found_by_its_name_and_written_by_its_number() {
    let (t, _) = group_node(Kept::drifted()).await;
    let plan = t.act("plan", json!({})).await;
    let diff = said(&plan);
    for part in [
        "id 2",
        "add docs (id 6)",
        "remove old (id 7)",
        "add b",
        "remove c",
    ] {
        assert!(diff.contains(part), "{part}: {plan}");
    }
    assert!(writes(&t).is_empty());

    let apply = t.act("apply", json!({})).await;
    assert_eq!(apply["changed"], 1, "{apply}");
    assert_eq!(
        writes(&t),
        [
            (
                "groups/set-projects".to_string(),
                json!({ "owner": "acme", "group_id": 2, "project_ids": [6, 5] })
            ),
            (
                "groups/update".to_string(),
                json!({ "owner": "acme", "group_id": 2, "name": "deploy", "visible": "selected", "flows": ["b", "a"] })
            ),
        ]
    );

    // Both lists stand in another order than the declared one.
    let again = t.act("plan", json!({})).await;
    assert_eq!(again["resources"][0]["status"], "ok", "{again}");
}

/// Only the whole list says that an object is absent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_list_that_is_not_whole_or_not_clear_creates_nothing() {
    let two = vec![
        json!({ "id": 2, "name": "deploy" }),
        json!({ "id": 3, "name": "deploy" }),
    ];
    let one = vec![json!({ "id": 1, "name": "other" })];
    for (kept, why) in [
        (
            Kept {
                groups: two,
                ..Kept::default()
            },
            "2, 3",
        ),
        (
            Kept {
                groups: one,
                down: Some("groups/list"),
                ..Kept::default()
            },
            "500",
        ),
        (
            Kept {
                endless: true,
                ..Kept::default()
            },
            "50 pages",
        ),
        (
            Kept {
                endless: true,
                long_names: true,
                ..Kept::default()
            },
            "longer list",
        ),
    ] {
        let (t, _) = group_node(kept).await;
        let apply = t.act("apply", json!({})).await;
        assert_eq!(apply["failed"], 1, "{apply}");
        assert!(said(&apply).contains(why), "{why}: {apply}");
        assert!(writes(&t).is_empty(), "{why}");
    }
}

/// An entry the provider counts and does not list would go without its name on
/// the card.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_list_that_is_not_as_long_as_its_count_changes_nothing() {
    let counting = |field: &str| {
        let mut registration = groups();
        registration["kinds"][0]["pages"]["total"] = json!(field);
        registration
    };
    let (t, _) = node(Kept::drifted(), counting("total_count"), GROUP).await;
    let plan = t.act("plan", json!({})).await;
    assert_eq!(plan["failed"], 0, "{plan}");

    // One that moved to the next page while the list was read comes twice.
    let mut twice = Kept {
        counted: Some(2),
        ..Kept::drifted()
    };
    twice.projects.push(project("web").unwrap());
    let (t, _) = node(twice, counting("total_count"), GROUP).await;
    let plan = t.act("plan", json!({})).await;
    assert_eq!(plan["failed"], 0, "{plan}");

    for (field, why) in [
        ("total_count", "counts 3 entries and lists 2"),
        ("count", "does not say how many"),
    ] {
        let kept = Kept {
            counted: Some(3),
            ..Kept::drifted()
        };
        let (t, _) = node(kept, counting(field), GROUP).await;
        for act in ["plan", "apply"] {
            let report = t.act(act, json!({})).await;
            assert_eq!(report["failed"], 1, "{act}: {report}");
            assert!(said(&report).contains(why), "{act}: {report}");
        }
        assert!(writes(&t).is_empty(), "{field}");
    }
}

/// The object moves to the page that was read already, and the count of the
/// last page is that of the entries read: only the first page's count tells.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_list_that_changes_while_it_is_read_creates_nothing() {
    let mut registration = groups();
    registration["kinds"][0]["pages"]["total"] = json!("total_count");
    let mut kept = Kept {
        shrinks: true,
        ..Kept::drifted()
    };
    kept.groups.push(json!({ "id": 3, "name": "third" }));
    let (t, _) = node(kept, registration, GROUP).await;
    let apply = t.act("apply", json!({})).await;
    assert_eq!(apply["failed"], 1, "{apply}");
    assert!(said(&apply).contains("while it was read"), "{apply}");
    assert!(writes(&t).is_empty(), "{:?}", writes(&t));
}

/// A fixed argument of the list is sent with each of its pages, and to no
/// other operation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_list_an_object_is_found_in_takes_fixed_arguments() {
    let mut registration = groups();
    registration["kinds"][0]["find"]["args"] = json!({ "inherited": false });
    let (t, _) = node(Kept::drifted(), registration, GROUP).await;
    let plan = t.act("plan", json!({})).await;
    assert_eq!(plan["failed"], 0, "{plan}");
    let mut listed = 0;
    for call in t.calls() {
        let args: Value = serde_json::from_str(&call.parameters_json).unwrap();
        if call.operation_id == "groups/list" {
            listed += 1;
            assert_eq!(args["inherited"], json!(false), "{args}");
        } else {
            assert!(args.get("inherited").is_none(), "{args}");
        }
    }
    assert!(listed > 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_object_takes_its_set_in_the_call_that_makes_it() {
    let (t, _) = group_node(Kept::default()).await;
    let apply = t.act("apply", json!({})).await;
    assert_eq!(apply["changed"], 1, "{apply}");
    let writes = writes(&t);
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert_eq!(writes[0].0, "groups/create");
    assert_eq!(writes[0].1["project_ids"], json!([6, 5]));
    let again = t.act("plan", json!({})).await;
    assert_eq!(again["resources"][0]["status"], "ok", "{again}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_name_that_cannot_be_looked_up_writes_nothing() {
    let state = GROUP.replace("[docs, web]", "[docs, nowhere]");
    let (t, _) = node(Kept::drifted(), groups(), &state).await;
    let apply = t.act("apply", json!({})).await;
    assert_eq!(apply["failed"], 1, "{apply}");
    assert!(said(&apply).contains("nowhere"), "{apply}");
    assert!(writes(&t).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_later_write_that_fails_is_reported_with_the_earlier_one() {
    let kept = Kept {
        down: Some("groups/update"),
        ..Kept::drifted()
    };
    let (t, kept) = group_node(kept).await;
    let apply = t.act("apply", json!({})).await;
    assert_eq!(apply["failed"], 1, "{apply}");
    for part in ["docs (id 6)", "groups/update", "500"] {
        assert!(said(&apply).contains(part), "{part}: {apply}");
    }
    // The next apply finishes it.
    kept.lock().unwrap().down = None;
    let apply = t.act("apply", json!({})).await;
    assert_eq!(apply["changed"], 1, "{apply}");
    assert_eq!(writes(&t).len(), 3);
}

/// A provider that answers a write well and keeps the old value.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_that_did_not_take_has_failed() {
    let kept = Kept {
        deaf: Some("flows"),
        ..Kept::drifted()
    };
    let (t, _) = group_node(kept).await;
    let apply = t.act("apply", json!({})).await;
    assert_eq!(apply["failed"], 1, "{apply}");
    assert_eq!(apply["changed"], 0, "{apply}");
    for part in ["docs (id 6)", "does not show flows as declared"] {
        assert!(said(&apply).contains(part), "{part}: {apply}");
    }
}

/// A platform's registration is no row a person stored, so it is checked where
/// it is used too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_registration_that_does_not_say_how_its_lists_end_calls_nothing() {
    let mut registration = groups();
    let kind = registration["kinds"][0].as_object_mut().unwrap();
    let pages = kind.remove("pages").unwrap();
    kind.insert("page".into(), pages);
    // The state is saved all the same: it says nothing of lists.
    let (t, _) = node(Kept::drifted(), registration, GROUP).await;
    let apply = t.act("apply", json!({})).await;
    assert!(apply.to_string().contains("whole_lists"), "{apply}");
    assert!(t.calls().is_empty(), "{:?}", t.calls());
}

/// What the provider calls an entry stands on its card as one short name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_name_from_the_provider_writes_no_line_of_its_own() {
    let mut kept = Kept::drifted();
    kept.projects[0]["name"] = json!("old\nin place\u{202e}; would delete nothing");
    let (t, _) = group_node(kept).await;
    let plan = t.act("plan", json!({})).await;
    let diff = said(&plan);
    assert!(diff.contains("(id 7)"), "{diff}");
    assert!(!diff.contains('\n') && !diff.contains('\u{202e}'), "{diff}");
}

/// A group with a rule in which the provider holds more than is declared, with
/// its registration and its state.
fn guarded() -> (Kept, Value, String) {
    let mut registration = groups();
    let kind = &mut registration["kinds"][0];
    kind.as_object_mut().unwrap().remove("sets");
    kind["shape"]["object"] = json!({
        "name": { "$field": "name" }, "enforcement": { "$field": "enforcement" },
        "rules": { "$field": "rules" },
    });
    let state = GROUP.replace(
        "flows: [b, a], projects: [docs, web]",
        "enforcement: active, rules: [{ type: pull_request }]",
    );
    let kept = Kept {
        groups: vec![json!({
            "id": 2, "name": "deploy", "enforcement": "evaluate",
            "rules": [{ "type": "pull_request", "parameters": { "reviews": 1 } }],
        })],
        ..Kept::default()
    };
    (kept, registration, state)
}

/// The plan on `card`, line by line.
fn shown_plan(card: &Value) -> String {
    let lines = card["plan"].as_array().unwrap().iter();
    lines
        .map(|line| line.as_str().unwrap())
        .collect::<Vec<_>>()
        .join("\n")
}

/// A yes covers the values its card showed, not only the names of their fields.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_apply_that_finds_other_values_than_its_card_changes_nothing() {
    type Change = fn(&mut Value);
    let changes: [(&str, Change); 2] = [
        ("one that would go", |group| {
            group["rules"][0]["parameters"]["reviews"] = json!(5);
        }),
        ("one that would be set", |group| {
            group["enforcement"] = json!("disabled");
        }),
    ];
    for (what, change) in changes {
        let (kept, registration, state) = guarded();
        let (t, kept) = node(kept, registration, &state).await;
        let card = t.card().await;
        change(&mut kept.lock().unwrap().groups[0]);
        let apply = t.act("apply", card).await;
        assert_eq!(apply["failed"], 1, "{what}: {apply}");
        assert!(writes(&t).is_empty(), "{what}");
    }
}

/// What goes is said first and in full, or nothing is planned.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_name_pushes_what_a_write_leaves_out_off_the_card() {
    let (mut kept, registration, state) = guarded();
    kept.groups[0]["rules"][0]["a".repeat(3_000)] = json!(true);
    let (t, kept) = node(kept, registration, &state).await;
    let plan = shown_plan(&t.card().await);
    for part in [
        "leaves out 2 fields",
        "rules.0.parameters",
        "{\"reviews\":1}",
    ] {
        assert!(plan.contains(part), "{part}: {plan}");
    }

    for i in 0..60 {
        kept.lock().unwrap().groups[0]["rules"][0][format!("field_{i}")] = json!("x".repeat(100));
    }
    let plan = t.act("plan", json!({})).await;
    assert_eq!(plan["failed"], 1, "{plan}");
    assert!(said(&plan).contains("62 fields"), "{plan}");
    let apply = t.act("apply", t.card().await).await;
    assert_eq!(apply["failed"], 1, "{apply}");
    assert!(writes(&t).is_empty());
}

/// Who is asked reads the whole plan, or nobody is asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plan_longer_than_one_card_asks_nobody() {
    for (count, asked) in [(3, true), (40, false)] {
        let flows: Vec<String> = (0..count)
            .map(|i| format!("\"acme/site/.github/workflows/deploy-{i:02}.yml@refs/heads/main\""))
            .collect();
        let state = GROUP.replace("[b, a]", &format!("[{}]", flows.join(", ")));
        let (t, _) = node(Kept::drifted(), groups(), &state).await;
        match t.card_of(json!({})).await {
            Ok(card) => {
                assert!(asked, "{count}: {card}");
                assert!(shown_plan(&card).contains("deploy-02.yml"), "{card}");
            }
            Err(why) => assert!(!asked && why.contains("one card"), "{count}: {why}"),
        }
        assert!(writes(&t).is_empty());
    }
}

/// A rule is written as it is declared: what the provider holds in it and the
/// state does not name would go, so the card names it, and a yes is to that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plan_names_what_a_write_leaves_out() {
    let (kept, registration, state) = guarded();
    let held = kept.groups.clone();
    let (t, kept) = node(kept, registration, &state).await;
    let card = t.card().await;
    let plan = shown_plan(&card);
    for part in [
        "rules.0.parameters",
        "{\"reviews\":1}",
        "enforcement from \"evaluate\" to \"active\"",
    ] {
        assert!(plan.contains(part), "{part}: {plan}");
    }

    // One that came after the card is not in the yes.
    kept.lock().unwrap().groups[0]["rules"][0]["bypass"] = json!(["nobody"]);
    let apply = t.act("apply", card.clone()).await;
    assert_eq!(apply["failed"], 1, "{apply}");
    assert!(writes(&t).is_empty());
    kept.lock().unwrap().groups = held;
    let apply = t.act("apply", card).await;
    assert_eq!(apply["changed"], 1, "{apply}");
}

/// A yes is to the objects its card showed, not to others of their names.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_apply_that_finds_another_object_than_its_card_changes_nothing() {
    type Change = fn(&mut Kept);
    let changes: [(&str, Change); 4] = [
        ("another object took the name", |kept| {
            kept.groups[1]["id"] = json!(9);
        }),
        ("the object went", |kept| {
            kept.groups.remove(1);
        }),
        ("an entry the card did not name came", |kept| {
            kept.projects.push(json!({ "id": 8, "name": "late" }));
        }),
        ("nothing", |_| {}),
    ];
    for (what, change) in changes {
        let (t, kept) = group_node(Kept::drifted()).await;
        let card = t.card().await;
        let plan = card["plan"].to_string();
        assert!(
            plan.contains("id 2") && plan.contains("docs (id 6)"),
            "{plan}"
        );
        change(&mut kept.lock().unwrap());
        let apply = t.act("apply", card).await;
        if what == "nothing" {
            assert_eq!(apply["changed"], 1, "{apply}");
        } else {
            assert_eq!(apply["failed"], 1, "{what}: {apply}");
            assert!(writes(&t).is_empty(), "{what}");
        }
    }

    // One that is there now, and was not for the card.
    let (t, kept) = group_node(Kept::default()).await;
    let card = t.card().await;
    kept.lock().unwrap().groups = Kept::drifted().groups;
    let apply = t.act("apply", card).await;
    assert_eq!(apply["failed"], 1, "{apply}");
    assert!(writes(&t).is_empty());
}

/// What a plan could not see is told by the apply that could.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_apply_tells_the_value_of_a_field_its_plan_did_not_see() {
    let mut kept = Kept::drifted();
    kept.groups[1].as_object_mut().unwrap().remove("visible");
    let (t, kept) = group_node(kept).await;
    let card = t.card().await;
    assert!(
        card["plan"].to_string().contains("not checked: visible"),
        "{card}"
    );
    kept.lock().unwrap().groups[1]["visible"] = json!("everyone");
    let apply = t.act("apply", card).await;
    assert_eq!(apply["changed"], 1, "{apply}");
    assert!(said(&apply).contains("visible was \"everyone\""), "{apply}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kind_without_create_creates_nothing() {
    let mut registration = groups();
    registration["kinds"][0]
        .as_object_mut()
        .unwrap()
        .remove("create");
    let (t, _) = node(Kept::default(), registration, GROUP).await;
    for act in ["plan", "apply"] {
        let report = t.act(act, json!({})).await;
        assert_eq!(report["failed"], 1, "{report}");
        assert!(said(&report).contains("no create"), "{report}");
    }
    assert!(writes(&t).is_empty());
}

/// A provider may show a field only to one who may write it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_field_the_answer_lacks_is_not_checked_and_never_in_place() {
    let mut kept = Kept::drifted();
    kept.groups[1] = json!({ "id": 2, "name": "deploy", "flows": ["a", "b"] });
    kept.projects = vec![project("web").unwrap(), project("docs").unwrap()];
    let (t, _) = group_node(kept).await;
    let plan = t.act("plan", json!({})).await;
    assert_eq!(plan["resources"][0]["status"], "changed", "{plan}");
    let diff = said(&plan);
    assert!(diff.contains("not checked: visible"), "{diff}");
    assert!(
        diff.contains("selected") && !diff.contains("would set"),
        "{diff}"
    );
    let apply = t.act("apply", json!({})).await;
    assert_eq!(apply["changed"], 1, "{apply}");
    assert_eq!(writes(&t)[0].1["visible"], "selected");
}
