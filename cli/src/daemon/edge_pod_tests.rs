// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A script stands in for Podman: it answers from files beside it and writes
//! each call to `calls`.

use super::super::edge_host::Outcome;
use super::*;
use serde_json::json;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

const SPEC: &str = r#"
apiVersion: v1
kind: Pod
metadata:
  name: web
  labels: { app: web }
spec:
  terminationGracePeriodSeconds: 40
  hostAliases:
    - { ip: 10.0.0.1, hostnames: [one, two] }
  containers:
    - name: app
      image: example.test/app:2
      args: ["--serve"]
      env:
        - { name: PASSWORD, value: "s3cret-now" }
        - { name: LEVEL, value: "info" }
      ports:
        - { containerPort: 8080, hostPort: 80, hostIP: 10.0.0.9 }
        - { containerPort: 9000 }
      volumeMounts:
        - { name: conf, mountPath: /etc/app, readOnly: true }
        - { name: data, mountPath: /data }
      readinessProbe:
        exec: { command: ["check", "it"] }
  volumes:
    - { name: conf, hostPath: { path: /srv/app/ } }
    - { name: data, persistentVolumeClaim: { claimName: app-data } }
"#;

const FAKE: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
echo "$*" >>"$dir/calls"
test "$(cat "$dir/mute" 2>/dev/null)" = "$1 $2" && exit 125
test "$(cat "$dir/loud" 2>/dev/null)" = "$1 $2" && exec head -c 5000000 /dev/zero
case "$1 $2" in
  "pod exists")
    test -e "$dir/exists" && exit "$(cat "$dir/exists")"
    test -e "$dir/pod.json" ;;
  "pod inspect") cat "$dir/pod.json" ;;
  "container inspect") cat "$dir/container.json" ;;
  "image inspect")
    test "$4" = "example.test/app:2" && test -e "$dir/new.json" && exec cat "$dir/new.json"
    cat "$dir/image.json" ;;
  "image exists") test ! -e "$dir/no-image" ;;
  "pull -q") echo "manifest unknown" >&2; test ! -e "$dir/no-image" ;;
  "ps --filter") test ! -e "$dir/stopped" && printf 'web-app false\nweb-infra true\n'; true ;;
  "ps --format") cat "$dir/beside" 2>/dev/null; true ;;
  "stop -t") touch "$dir/stopped"; exit 125 ;;
  "kube play")
    test -e "$dir/refused" && { echo "Error: PASSWORD: s3cret-now is wrong" >&2; exit 125; }
    rm -f "$dir/stopped"
    cp "$dir/pod.after" "$dir/pod.json"
    cp "$dir/container.after" "$dir/container.json" ;;
  "exec web-app") test ! -e "$dir/deaf" ;;
esac
"#;

/// The pod of [`SPEC`] as Podman describes it when it runs.
fn running_pod() -> Value {
    json!({
        "Name": "web",
        "Labels": { "app": "web", "aegis.deploy/fingerprint": "abc" },
        "InfraContainerID": "i1",
        "InfraConfig": {
            "Networks": ["apps"],
            "HostAdd": ["one:10.0.0.1", "two:10.0.0.1"],
            "PortBindings": { "8080/tcp": [{ "HostIp": "10.0.0.9", "HostPort": "80" }] },
        },
        "Containers": [{ "Id": "i1", "Name": "web-infra" }, { "Id": "c1", "Name": "web-app" }],
    })
}

fn running_container() -> Value {
    json!({
        "Image": "sha256:aaa",
        "ImageName": "example.test/app:2",
        "Path": "/entry",
        "Args": ["--serve"],
        "State": { "Running": true, "Status": "running", "Pid": 0 },
        "Config": { "Env": [
            "PATH=/bin", "container=podman", "HOSTNAME=web", "FROM_IMAGE=1",
            "PASSWORD=s3cret-now", "LEVEL=info",
        ], "User": "" },
        "HostConfig": {
            "Privileged": false, "CapAdd": [], "CapDrop": [], "SecurityOpt": [],
            "GroupAdd": [], "Devices": [], "ReadonlyRootfs": false,
            "PidMode": "private", "IpcMode": "container:i1",
            "Memory": 0, "MemoryReservation": 0, "NanoCpus": 0, "CpuQuota": 0,
            "CpuShares": 0, "CpusetCpus": "", "PidsLimit": 2048,
        },
        "Mounts": [
            { "Type": "bind", "Source": "/srv/app", "Destination": "/etc/app", "RW": false },
            { "Type": "volume", "Name": "app-data", "Source": "/v/app-data", "Destination": "/data", "RW": true },
            { "Type": "volume", "Name": "0123456789abcdef".repeat(4), "Destination": "/cache", "RW": true },
        ],
    })
}

fn image() -> Value {
    json!({
        "Id": "aaa",
        "Config": { "Env": ["PATH=/bin", "FROM_IMAGE=1"], "Entrypoint": ["/entry"], "Cmd": ["--help"] },
    })
}

struct Fake {
    dir: tempfile::TempDir,
    host: Host,
}

/// A host on which `pod` and `container` run, and on which a play makes the
/// pod of [`SPEC`].
fn fake(pod: Option<Value>, container: Value) -> Fake {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("podman");
    std::fs::write(&script, FAKE).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let host = Host {
        podman: vec!["sh".into(), script.display().to_string()],
        dir: dir.path().join("pods"),
        owner: std::fs::metadata(dir.path()).unwrap().uid(),
        pause: Duration::from_millis(5),
    };
    let fake = Fake { dir, host };
    if let Some(pod) = pod {
        // Podman 5 answers a list, Podman 4 an object.
        fake.write("pod.json", &json!([pod]).to_string());
    }
    fake.write("container.json", &json!([container]).to_string());
    fake.write("image.json", &json!([image()]).to_string());
    fake.write("pod.after", &running_pod().to_string());
    fake.write("container.after", &json!([running_container()]).to_string());
    fake
}

impl Fake {
    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.dir.path().join(name), text).unwrap();
    }
    fn remove(&self, name: &str) {
        std::fs::remove_file(self.dir.path().join(name)).unwrap();
    }
    fn mark(&self) -> Option<String> {
        std::fs::read_to_string(self.host.dir.join("web.sha256")).ok()
    }
    /// The calls that change something, in order, by their first two words.
    fn acts(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("calls"))
            .unwrap_or_default()
            .lines()
            .map(|l| l.split(' ').take(2).collect::<Vec<_>>().join(" "))
            .filter(|l| matches!(l.as_str(), "pull -q" | "stop -t" | "pod stop" | "kube play"))
            .collect()
    }
    async fn settle(&self, spec: &str, check: bool) -> Report {
        self.host.settle(&wanted(spec), check, false).await
    }
}

fn wanted(spec: &str) -> Wanted<'_> {
    Wanted {
        name: "web",
        spec,
        network: Some("apps"),
        ip: None,
        healthy_within: Duration::from_millis(40),
        wait_for: None,
    }
}

fn named(report: &Report) -> Vec<String> {
    report
        .changes
        .iter()
        .map(|c| format!("{} {} {}", c.what, c.name, c.change))
        .collect()
}

#[tokio::test]
async fn an_equal_pod_is_taken_over_and_never_restarted() {
    let f = fake(Some(running_pod()), running_container());
    let plan = f.settle(SPEC, true).await;
    assert_eq!(plan.outcome, Outcome::Ok);
    assert!(plan.diff.starts_with("in place"), "{}", plan.diff);
    assert_eq!(f.mark(), None, "a plan writes nothing");

    let applied = f.settle(SPEC, false).await;
    assert!(applied.diff.starts_with("taken over"), "{}", applied.diff);
    assert!(f.mark().is_some());
    assert_eq!(f.settle(SPEC, false).await.diff, "pod unchanged");
    assert_eq!(f.acts(), Vec::<String>::new());
}

#[tokio::test]
async fn an_equal_pod_that_does_not_answer_is_left_and_said() {
    let f = fake(Some(running_pod()), running_container());
    f.write("deaf", "");
    let report = f.settle(SPEC, false).await;
    assert_eq!(report.outcome, Outcome::Failed);
    assert!(
        report.diff.contains("nothing was changed"),
        "{}",
        report.diff
    );
    assert_eq!((f.mark(), f.acts()), (None, Vec::new()));
}

#[tokio::test]
async fn a_plan_names_only_the_image_when_only_the_image_differs() {
    let mut old = running_container();
    old["ImageName"] = json!("example.test/app:1");
    let f = fake(Some(running_pod()), old);
    f.write("new.json", &json!([{ "Id": "bbb" }]).to_string());
    let plan = f.settle(SPEC, true).await;
    assert_eq!(
        plan.diff,
        "would replace: image of app: example.test/app:1 -> example.test/app:2"
    );
    assert_eq!(named(&plan), ["image app changed"]);
    // The tag is the same and the image behind it is newer.
    let f = fake(Some(running_pod()), running_container());
    f.write("new.json", &json!([{ "Id": "bbb" }]).to_string());
    let plan = f.settle(SPEC, true).await;
    assert!(plan.diff.contains("an older build of it"), "{}", plan.diff);
}

#[tokio::test]
async fn an_environment_entry_is_named_and_its_value_is_in_no_report() {
    let mut old = running_container();
    old["Config"]["Env"] = json!([
        "PATH=/bin",
        "FROM_IMAGE=1",
        "PASSWORD=s3cret-before",
        "GONE=s3cret-gone",
    ]);
    old["Args"] = json!(["--serve", "--key=s3cret-arg"]);
    let f = fake(Some(running_pod()), old);
    let plan = f.settle(SPEC, true).await;
    assert_eq!(
        named(&plan),
        [
            "environment app: GONE removed",
            "environment app: LEVEL added",
            "environment app: PASSWORD changed",
            "command app changed",
        ]
    );
    let all = format!("{} {}", plan.diff, json!(plan.changes));
    assert!(!all.contains("s3cret"), "{all}");
    let hash = hex::encode(Sha256::digest(b"s3cret-now"));
    assert!(!all.contains(&hash[..8]), "{all}");
    assert!(plan
        .changes
        .iter()
        .all(|c| c.from.is_none() && c.to.is_none()));
}

#[tokio::test]
async fn mounts_ports_names_and_the_network_are_compared() {
    let mut pod = running_pod();
    pod["Labels"]["app"] = json!("old");
    pod["InfraConfig"]["Networks"] = json!(["other"]);
    pod["InfraConfig"]["HostAdd"] = json!(["one;three:10.0.0.1"]);
    pod["InfraConfig"]["PortBindings"] =
        json!({ "8080/tcp": [{ "HostIp": "", "HostPort": "80" }] });
    let mut old = running_container();
    old["Mounts"] = json!([
        { "Type": "bind", "Source": "/srv/app", "Destination": "/etc/app", "RW": true },
        { "Type": "bind", "Source": "/tmp/x", "Destination": "/x", "RW": true },
    ]);
    let f = fake(Some(pod), old);
    let plan = f.settle(SPEC, true).await;
    assert_eq!(
        named(&plan),
        [
            "label app changed",
            "network apps changed",
            "host alias two:10.0.0.1 added",
            "host alias three:10.0.0.1 removed",
            "port 10.0.0.9:80->8080/tcp added",
            "port 0.0.0.0:80->8080/tcp removed",
            "mount app: /data added",
            "mount app: /etc/app changed",
            "mount app: /x removed",
        ]
    );
    let etc = plan.changes.iter().find(|c| c.name == "app: /etc/app");
    let etc = etc.unwrap();
    assert_eq!(etc.from.as_deref(), Some("/srv/app, read-write"));
    assert_eq!(etc.to.as_deref(), Some("/srv/app, read-only"));
}

#[tokio::test]
async fn a_container_that_stopped_and_one_not_described_are_differences() {
    let mut stopped = running_container();
    stopped["State"] = json!({ "Running": false, "Status": "exited", "Pid": 0 });
    let mut pod = running_pod();
    pod["Containers"] = json!([
        { "Id": "i1", "Name": "web-infra" },
        { "Id": "c1", "Name": "web-app" },
        { "Id": "c2", "Name": "web-more" },
    ]);
    let f = fake(Some(pod), stopped);
    let plan = f.settle(SPEC, true).await;
    assert_eq!(
        named(&plan),
        ["container app changed", "container more removed"]
    );
}

#[tokio::test]
async fn a_part_that_cannot_be_compared_is_said_and_the_pod_is_not_taken_over() {
    let spec = SPEC.replace(
        "      readinessProbe:",
        "      livenessProbe: { exec: { command: [x] } }\n      readinessProbe:",
    );
    let f = fake(Some(running_pod()), running_container());
    let plan = f.settle(&spec, true).await;
    assert_eq!(
        plan.diff,
        "would replace: could not compare livenessProbe of app"
    );
    // Played by this daemon, it is the one described.
    f.settle(&spec, false).await;
    assert_eq!(f.settle(&spec, true).await.diff, "pod unchanged");
}

/// A state that takes a right or a limit away must not read as applied while
/// the container keeps it.
#[tokio::test]
async fn a_setting_the_state_does_not_name_is_a_difference() {
    for (field, value, name) in [
        ("Privileged", json!(true), "privileged"),
        ("CapAdd", json!(["CAP_SYS_ADMIN"]), "added capabilities"),
        ("CapDrop", json!(["CAP_CHOWN"]), "dropped capabilities"),
        (
            "SecurityOpt",
            json!(["seccomp=unconfined"]),
            "security options",
        ),
        ("GroupAdd", json!(["keep-groups"]), "more groups"),
        (
            "Devices",
            json!([{ "PathInContainer": "/dev/kvm" }]),
            "devices",
        ),
        ("ReadonlyRootfs", json!(true), "read-only root"),
        ("PidMode", json!("host"), "the host's processes"),
        ("IpcMode", json!("host"), "the host's shared memory"),
        ("Memory", json!(1_073_741_824_u64), "memory limit"),
        ("NanoCpus", json!(2_000_000_000_u64), "CPU limit"),
    ] {
        let mut old = running_container();
        old["HostConfig"][field] = value;
        let f = fake(Some(running_pod()), old);
        let plan = f.settle(SPEC, true).await;
        assert_eq!(
            named(&plan),
            [format!("setting app: {name} removed")],
            "{field}: {}",
            plan.diff
        );
        let applied = f.settle(SPEC, false).await;
        assert!(applied.diff.starts_with("replaced"), "{}", applied.diff);
    }
    let mut old = running_container();
    old["Config"]["User"] = json!("1000");
    let f = fake(Some(running_pod()), old);
    assert_eq!(named(&f.settle(SPEC, true).await), ["user app changed"]);
}

/// A limit the state names is one this daemon does not compare, not one that
/// goes away.
#[tokio::test]
async fn a_limit_the_state_names_is_not_called_removed() {
    let spec = SPEC.replace(
        "      readinessProbe:",
        "      resources: { limits: { memory: 1Gi } }\n      readinessProbe:",
    );
    let mut limited = running_container();
    limited["HostConfig"]["Memory"] = json!(1_073_741_824_u64);
    let f = fake(Some(running_pod()), limited);
    assert_eq!(
        f.settle(&spec, true).await.diff,
        "would replace: could not compare resources of app"
    );
}

/// AEGIS DEC-132 clause 13: a pod's fixed address reaches Podman, and a pod
/// that runs at another one is not the one described.
#[tokio::test]
async fn a_pods_fixed_address_is_given_to_podman_and_compared() {
    let at = |ip: &str| {
        let mut container = running_container();
        container["NetworkSettings"] = json!({ "Networks": { "apps": { "IPAddress": ip } } });
        container
    };
    let pinned = Wanted {
        ip: Some(Ipv4Addr::new(10, 89, 0, 253)),
        ..wanted(SPEC)
    };
    let f = fake(Some(running_pod()), at("10.89.0.7"));
    f.write("container.after", &json!([at("10.89.0.253")]).to_string());
    let plan = f.host.settle(&pinned, true, false).await;
    assert_eq!(named(&plan), ["address 10.89.0.253 changed"]);

    let applied = f.host.settle(&pinned, false, false).await;
    assert!(applied.diff.starts_with("replaced"), "{}", applied.diff);
    let calls = std::fs::read_to_string(f.dir.path().join("calls")).unwrap();
    let played = "kube play --replace --network apps --ip 10.89.0.253 ";
    assert!(calls.contains(played), "{calls}");
    let again = f.host.settle(&pinned, false, false).await;
    assert_eq!(again.diff, "pod unchanged");
}

/// A pod with no fixed address keeps the mark it had before there was one, so
/// this daemon's update replaces no pod.
#[tokio::test]
async fn a_pod_with_no_fixed_address_keeps_its_mark() {
    let f = fake(Some(running_pod()), running_container());
    f.settle(SPEC, false).await;
    let mark = hex::encode(Sha256::digest(format!("apps\0{SPEC}").as_bytes()));
    assert_eq!(f.mark(), Some(mark));
}

#[tokio::test]
async fn a_fixed_address_that_is_not_one_address_on_a_network_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    for bad in [
        json!({ "ip": "10.89.0.253" }),
        json!({ "network": "apps", "ip": "10.89.0.0/24" }),
        json!({ "network": "apps", "ip": "*" }),
        json!({ "network": "apps", "ip": 10 }),
    ] {
        let mut pod = json!({ "name": "web", "spec": SPEC, "user": "nobody" });
        for (key, value) in bad.as_object().unwrap() {
            pod[key] = value.clone();
        }
        let report = pod_in(dir.path(), &pod, true, false).await;
        assert_eq!(report.outcome, Outcome::Failed, "{bad}");
        assert!(report.diff.contains("one IPv4 address"), "{}", report.diff);
    }
}

#[tokio::test]
async fn a_pod_on_a_network_the_state_does_not_name_is_not_taken_over() {
    let unnamed = Wanted {
        network: None,
        ..wanted(SPEC)
    };
    for (on_the_host, networks, same) in [
        (false, json!(["podman-default-kube-network"]), true),
        (false, json!(["other"]), false),
        (true, json!([]), false),
    ] {
        let mut pod = running_pod();
        pod["InfraConfig"]["HostNetwork"] = json!(on_the_host);
        pod["InfraConfig"]["Networks"] = networks;
        let f = fake(Some(pod), running_container());
        let plan = f.host.settle(&unnamed, true, false).await;
        if same {
            assert!(plan.diff.starts_with("in place"), "{}", plan.diff);
        } else {
            assert_eq!(
                named(&plan),
                ["network podman-default-kube-network changed"],
                "{}",
                plan.diff
            );
        }
    }
}

#[tokio::test]
async fn the_infra_name_is_compared_and_another_annotation_is_said() {
    let with = |annotation: &str| {
        SPEC.replace(
            "  labels: { app: web }",
            &format!("  labels: {{ app: web }}\n  annotations: {{ {annotation} }}"),
        )
    };
    let f = fake(Some(running_pod()), running_container());
    let same = with("io.podman.annotations.infra.name: web-infra");
    let plan = f.settle(&same, true).await;
    assert!(plan.diff.starts_with("in place"), "{}", plan.diff);
    let another = with("io.podman.annotations.infra.name: web-net");
    let plan = f.settle(&another, true).await;
    assert_eq!(named(&plan), ["infra container web-net changed"]);
    let unknown = with("io.podman.annotations.userns: host");
    assert_eq!(
        f.settle(&unknown, true).await.diff,
        "would replace: could not compare annotation io.podman.annotations.userns"
    );
}

/// When Podman does not answer, nothing was seen: that is said, with this
/// daemon's own mark or without, and the pod is left alone.
#[tokio::test]
async fn a_pod_podman_does_not_describe_is_never_unchanged() {
    for marked in [true, false] {
        for call in [
            "pod exists",
            "pod inspect",
            "container inspect",
            "image inspect",
        ] {
            let f = fake(Some(running_pod()), running_container());
            if marked {
                f.settle(SPEC, false).await;
            }
            assert_eq!(f.mark().is_some(), marked);
            f.write("mute", call);
            for check in [true, false] {
                let report = f.settle(SPEC, check).await;
                assert_eq!(report.outcome, Outcome::Failed, "{call}: {}", report.diff);
                assert!(
                    report.diff.contains("podman did not"),
                    "{call}: {}",
                    report.diff
                );
            }
            assert_eq!(f.mark().is_some(), marked, "{call}");
            assert_eq!(f.acts(), Vec::<String>::new(), "{call}");
            f.remove("mute");
            let seen = f.settle(SPEC, true).await;
            assert_eq!(seen.outcome, Outcome::Ok, "{call}: {}", seen.diff);
        }
    }
}

/// A description that is too long is not read at all, so nothing was seen.
#[tokio::test]
async fn a_description_too_long_to_read_is_no_description() {
    for call in ["pod inspect", "container inspect", "image inspect"] {
        let f = fake(Some(running_pod()), running_container());
        f.write("loud", call);
        for check in [true, false] {
            let report = f.settle(SPEC, check).await;
            assert_eq!(report.outcome, Outcome::Failed, "{call}: {}", report.diff);
            assert!(
                report.diff.contains("podman did not describe"),
                "{call}: {}",
                report.diff
            );
        }
        assert_eq!((f.mark(), f.acts()), (None, Vec::new()), "{call}");
    }
}

/// Podman says with 1 that there is no pod, and a host without Podman has
/// none (127). Whatever else ended the question answered nothing.
#[tokio::test]
async fn only_an_answer_says_that_there_is_no_pod() {
    for (code, starts) in [("1", true), ("127", true), ("125", false), ("143", false)] {
        let f = fake(Some(running_pod()), running_container());
        f.write("exists", code);
        let plan = f.settle(SPEC, true).await;
        if starts {
            assert_eq!(plan.diff, "would start", "{code}");
        } else {
            assert_eq!(plan.outcome, Outcome::Failed, "{code}: {}", plan.diff);
            f.settle(SPEC, false).await;
            assert_eq!(f.acts(), Vec::<String>::new(), "{code}");
        }
    }
}

/// A list that Podman does not give is not an empty one.
#[tokio::test]
async fn a_list_podman_does_not_give_is_said() {
    let mut old = running_container();
    old["Image"] = json!("ccc");
    let want = Wanted {
        wait_for: Some(("step-", Duration::from_millis(20))),
        ..wanted(SPEC)
    };
    for (call, says) in [
        (
            "ps --format",
            "podman did not say what still runs beside it",
        ),
        ("ps --filter", "after a stop that was not seen to end"),
    ] {
        let f = fake(Some(running_pod()), old.clone());
        f.write("mute", call);
        let report = f.host.settle(&want, false, false).await;
        assert_eq!(report.outcome, Outcome::Changed, "{}", report.diff);
        assert!(report.diff.contains(says), "{}", report.diff);
    }
}

/// A command carries every number as a decimal.
#[tokio::test]
async fn seconds_that_arrive_as_decimals_are_read() {
    let dir = tempfile::tempdir().unwrap();
    let asked = |healthy_within: Value, seconds: Value| {
        json!({
            "name": "web", "spec": SPEC, "user": "edge-pod-test-no-such-user",
            "healthy_within": healthy_within,
            "wait_for": { "containers": "step-", "seconds": seconds },
        })
    };
    for (healthy_within, seconds, says) in [
        (json!(60.0), json!(30.0), "no user"),
        (json!(60), json!(30), "no user"),
        (json!(60.5), json!(30.0), "healthy_within must be"),
        (json!(301.0), json!(30.0), "healthy_within must be"),
        (json!(60.0), json!(0.0), "wait_for needs"),
    ] {
        let r = asked(healthy_within, seconds);
        let report = pod_in(dir.path(), &r, true, false).await;
        assert_eq!(report.outcome, Outcome::Failed);
        assert!(report.diff.contains(says), "{says}: {}", report.diff);
    }
}

#[tokio::test]
async fn a_new_pod_podman_does_not_describe_keeps_no_mark() {
    let f = fake(None, running_container());
    f.write("mute", "container inspect");
    let report = f.settle(SPEC, false).await;
    assert_eq!(report.outcome, Outcome::Failed);
    assert!(
        report
            .diff
            .contains("podman did not describe container app"),
        "{}",
        report.diff
    );
    assert_eq!(f.mark(), None);
}

#[tokio::test]
async fn a_replaced_pod_is_stopped_first_and_waited_for() {
    let mut old = running_container();
    old["ImageName"] = json!("example.test/app:1");
    old["Image"] = json!("ccc");
    let f = fake(Some(running_pod()), old);
    let report = f.settle(SPEC, false).await;
    assert_eq!(report.outcome, Outcome::Changed);
    assert!(
        report.diff.starts_with("replaced, ready after"),
        "{}",
        report.diff
    );
    assert_eq!(f.acts(), ["stop -t", "pod stop", "kube play"]);
    let calls = std::fs::read_to_string(f.dir.path().join("calls")).unwrap();
    assert!(calls.contains("stop -t 40 web-app\n"), "{calls}");
    assert!(
        calls.contains("kube play --replace --network apps "),
        "{calls}"
    );
    assert!(calls.contains("exec web-app check it\n"), "{calls}");
    assert_eq!(f.settle(SPEC, false).await.diff, "pod unchanged");
}

#[tokio::test]
async fn a_pod_that_never_answers_fails_and_keeps_no_mark() {
    let f = fake(None, running_container());
    f.write("deaf", "");
    let report = f.settle(SPEC, false).await;
    assert_eq!(report.outcome, Outcome::Failed);
    assert!(
        report
            .diff
            .contains("container app did not answer its readiness probe within"),
        "{}",
        report.diff
    );
    assert_eq!(f.mark(), None);
    // Once it answers, the next apply takes it over and restarts nothing.
    f.remove("deaf");
    assert!(f.settle(SPEC, false).await.diff.starts_with("taken over"));
    assert_eq!(f.acts(), ["kube play"]);
}

#[tokio::test]
async fn an_image_that_cannot_be_pulled_stops_nothing() {
    let mut old = running_container();
    old["Image"] = json!("ccc");
    let f = fake(Some(running_pod()), old);
    f.write("no-image", "");
    let report = f.settle(SPEC, false).await;
    assert_eq!(report.outcome, Outcome::Failed);
    assert!(
        report.diff.contains("nothing was stopped"),
        "{}",
        report.diff
    );
    assert!(report.diff.contains("manifest unknown"), "{}", report.diff);
    assert_eq!(f.acts(), ["pull -q"]);
}

#[tokio::test]
async fn what_podman_describes_otherwise_after_a_play_is_no_difference_later() {
    let f = fake(None, running_container());
    let mut after = running_pod();
    after["InfraConfig"]["HostAdd"] = json!([]);
    f.write("pod.after", &after.to_string());
    f.settle(SPEC, false).await;
    assert_eq!(f.settle(SPEC, true).await.diff, "pod unchanged");
    // A change made by hand afterwards is one.
    let mut by_hand = running_container();
    by_hand["Args"] = json!(["--other"]);
    f.write("container.json", &json!([by_hand]).to_string());
    assert_eq!(
        f.settle(SPEC, true).await.diff,
        "would replace: command app changed"
    );
}

#[tokio::test]
async fn containers_beside_the_pod_are_waited_for_up_to_the_limit() {
    let mut old = running_container();
    old["Image"] = json!("ccc");
    let f = fake(Some(running_pod()), old);
    f.write("beside", "step-1\nanother\n");
    let want = Wanted {
        wait_for: Some(("step-", Duration::from_millis(20))),
        ..wanted(SPEC)
    };
    let report = f.host.settle(&want, false, false).await;
    assert!(
        report
            .diff
            .starts_with("replaced, with step-1 still running after"),
        "{}",
        report.diff
    );
    assert_eq!(f.acts(), ["stop -t", "pod stop", "kube play"]);
}

#[tokio::test]
async fn the_spec_on_disk_is_its_owners_alone() {
    let f = fake(None, running_container());
    f.settle(SPEC, false).await;
    let mode = std::fs::metadata(f.host.dir.join("web.yaml"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[tokio::test]
async fn a_mode_that_differs_is_mended_and_the_equal_pod_is_not_restarted() {
    let f = fake(Some(running_pod()), running_container());
    std::fs::create_dir(&f.host.dir).unwrap();
    std::fs::set_permissions(&f.host.dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    for (check, words) in [(true, "in place"), (false, "taken over")] {
        let report = f.settle(SPEC, check).await;
        assert_eq!(report.outcome, Outcome::Changed);
        assert!(report.diff.starts_with(words), "{}", report.diff);
        assert!(report.diff.contains("mode 755 -> 711"), "{}", report.diff);
    }
    // Its own marks are private from the start, so nothing is left to mend.
    let again = f.settle(SPEC, false).await;
    assert_eq!(again.outcome, Outcome::Ok);
    assert_eq!(again.diff, "pod unchanged");
    assert_eq!(f.acts(), Vec::<String>::new());
}

#[tokio::test]
async fn what_podman_says_of_a_refused_pod_holds_no_value() {
    let f = fake(None, running_container());
    f.write("refused", "");
    let report = f.settle(SPEC, false).await;
    assert_eq!(report.outcome, Outcome::Failed);
    assert_eq!(report.diff, "Error: PASSWORD: [value] is wrong");
    let at = report.at.expect("podman said it");
    assert_eq!((at.step, at.code), ("podman kube play", Some(125)));
    assert_eq!(f.mark(), None);
}

#[test]
fn a_probe_is_asked_inside_the_pods_network() {
    let c = json!({
        "ports": [{ "name": "http", "containerPort": 8088 }],
        "readinessProbe": { "httpGet": { "path": "/health", "port": "http" } },
    });
    let Some(Probe::Http(argv)) = probe_of(&c, 42, "web-app") else {
        panic!("an http probe");
    };
    let line = argv.join(" ");
    assert!(
        line.starts_with("timeout 5 nsenter -t 42 -n curl "),
        "{line}"
    );
    assert!(line.ends_with(" http://127.0.0.1:8088/health"), "{line}");
    let c = json!({ "readinessProbe": { "tcpSocket": { "port": 5433 } } });
    let Some(Probe::Tcp(argv)) = probe_of(&c, 42, "db") else {
        panic!("a tcp probe");
    };
    assert_eq!(argv.last().unwrap(), "exec 3<>/dev/tcp/127.0.0.1/5433");
}

#[test]
fn a_sysctl_is_compared_with_the_pods_own() {
    let spec = SPEC.replace(
        "  hostAliases:",
        "  securityContext: { sysctls: [{ name: net.x, value: \"0\" }] }\n  hostAliases:",
    );
    let pod = pod_of(&spec).unwrap();
    let mut running = Running {
        pod: running_pod(),
        containers: BTreeMap::from([("web-app".to_string(), running_container())]),
        images: HashMap::from([("aaa".to_string(), image())]),
        ..Running::default()
    };
    let seen = compare(&pod, &wanted(&spec), &running);
    assert_eq!(seen.not_compared, ["sysctl net.x"]);
    running.sysctls.insert("net.x".into(), "1".into());
    let seen = compare(&pod, &wanted(&spec), &running);
    assert_eq!(seen.changes[0].what, "sysctl");
    running.sysctls.insert("net.x".into(), "0".into());
    let seen = compare(&pod, &wanted(&spec), &running);
    assert!(seen.changes.is_empty() && seen.not_compared.is_empty());
}
