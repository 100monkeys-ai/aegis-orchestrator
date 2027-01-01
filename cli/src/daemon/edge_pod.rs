// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The `pod` resource of a host state (ADR-157 D2): a Podman pod described by
//! a Kubernetes manifest and played as one rootless user.
//!
//! The rendered spec is compared with the pod that runs, field by field, so a
//! plan names what differs and a pod that is already the one described is
//! taken over and never restarted. A difference is reported by its name: an
//! environment entry's or a command's value never leaves this file, nor does
//! its length or a hash of it.
//!
//! What the running pod holds beyond the spec, such as `privileged` or the
//! host's network, is a difference too. A pod Podman does not describe is a
//! failure: nothing was seen, so nothing is said of it and nothing is done.
//! Not looked at in the pod that runs: sysctls the spec does not name, the
//! limits of processes and files, the restart policy, the working directory
//! and the user namespace.
//!
//! A pod is replaced in this order: its images are pulled, its containers are
//! stopped while the pod's network is still up, the new pod is played, and
//! the apply waits until each container runs and answers its readiness probe.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::edge_apply_lock::whole;
use super::edge_host::{
    changed, failed, failed_at, keep_pods_private, ok, run, run_coded, s, uid_of,
    without_pod_values, write_private, Change, Outcome, Report, HOST_STATE_DIR,
};

/// How long a new pod may take to answer its readiness probes, unless the
/// resource names `healthy_within` (seconds). With the wait before the stop
/// and the stop itself it stays below what one host may take for an apply.
const HEALTHY_WITHIN: u64 = 240;
const LONGEST_HEALTHY_WITHIN: u64 = 300;
/// The longest `wait_for` may hold a replacement back.
const LONGEST_WAIT_FOR: u64 = 240;
/// A container's time to stop when the spec names none, and the most it gets.
const STOP_GRACE: u64 = 30;
const LONGEST_STOP_GRACE: u64 = 120;
/// What the engine itself adds to a container's environment.
const ENGINE_ENV: &[&str] = &["PATH", "HOME", "HOSTNAME", "TERM", "container"];
/// The network Podman gives a kube pod when none is named.
const KUBE_NETWORK: &str = "podman-default-kube-network";
/// The annotation that names the pod's infra container.
const INFRA_NAME: &str = "io.podman.annotations.infra.name";
/// The most differences the one-line answer names; the report has them all.
const NAMED_IN_A_LINE: usize = 12;

/// How this host's Podman is reached. The tests put a script in its place.
struct Host {
    /// The words before Podman's own: the user it runs as, and `podman`.
    podman: Vec<String>,
    /// Where the texts and the marks of the pods this daemon played are kept.
    dir: PathBuf,
    /// The spec's owner on disk: Podman reads it as that user.
    owner: u32,
    /// The pause between two looks at a pod that starts or stops.
    pause: Duration,
}

/// What a `pod` resource asks for.
struct Wanted<'a> {
    name: &'a str,
    spec: &'a str,
    network: Option<&'a str>,
    /// Its one fixed address on `network`, for a pod something else pins
    /// (AEGIS DEC-132 clause 13).
    ip: Option<Ipv4Addr>,
    healthy_within: Duration,
    /// Containers beside the pod that end before it is stopped: the start of
    /// their names, and how long to wait for them at most.
    wait_for: Option<(&'a str, Duration)>,
}

impl Wanted<'_> {
    /// Where the pod is played is part of what it is: a change replaces it. A
    /// network name holds no `:`, so an address never reads as part of one.
    fn fingerprint(&self) -> String {
        let mut whole = self.network.unwrap_or("").to_string();
        if let Some(ip) = self.ip {
            whole.push_str(&format!(":{ip}"));
        }
        whole.push('\0');
        whole.push_str(self.spec);
        hex::encode(Sha256::digest(whole.as_bytes()))
    }
}

/// The pod that runs, as Podman describes it.
#[derive(Default)]
struct Running {
    pod: Value,
    /// Its containers by name, without the infra container.
    containers: BTreeMap<String, Value>,
    /// The images its containers were started from, by id.
    images: HashMap<String, Value>,
    /// The id this host holds for each image the spec names.
    held: HashMap<String, String>,
    /// The sysctls the spec sets, as the pod's network has them.
    sysctls: BTreeMap<String, String>,
    /// The address it has on the network the state names, empty when it has
    /// none there. Looked at only when the state fixes one.
    address: Option<String>,
}

#[derive(Default)]
struct Comparison {
    changes: Vec<Change>,
    /// Parts of the spec this daemon does not know how to compare.
    not_compared: Vec<String>,
    /// What Podman did not describe, so that nothing is known of it.
    unseen: Vec<String>,
}

pub(super) async fn pod(r: &Value, check: bool, restart: bool) -> Report {
    pod_in(&Path::new(HOST_STATE_DIR).join("pods"), r, check, restart).await
}

/// [`pod`], its text and its marks kept in `dir`.
pub(super) async fn pod_in(dir: &Path, r: &Value, check: bool, restart: bool) -> Report {
    let (Some(name), Some(spec), Some(as_user)) = (s(r, "name"), s(r, "spec"), s(r, "user")) else {
        return failed("pod needs name, spec and user");
    };
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return failed(format!("pod name {name:?} is not a name"));
    }
    let network = s(r, "network");
    if let Some(n) = network {
        if n.is_empty()
            || !n
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
        {
            return failed(format!("pod network {n:?} is not a network name"));
        }
    }
    let ip = match r.get("ip") {
        None | Some(Value::Null) => None,
        Some(given) => match given.as_str().and_then(|ip| ip.parse::<Ipv4Addr>().ok()) {
            Some(ip) if network.is_some() => Some(ip),
            _ => {
                return failed(format!(
                    "pod ip {given} is not one IPv4 address on a network"
                ))
            }
        },
    };
    let seconds = |v: Option<&Value>, default: u64, most: u64| match v {
        None | Some(Value::Null) => Some(default),
        Some(v) => whole(v).filter(|n| (1..=most).contains(n)),
    };
    let Some(healthy) = seconds(
        r.get("healthy_within"),
        HEALTHY_WITHIN,
        LONGEST_HEALTHY_WITHIN,
    ) else {
        return failed(format!(
            "pod healthy_within must be 1 to {LONGEST_HEALTHY_WITHIN} seconds"
        ));
    };
    let wait_for = match r.get("wait_for") {
        None | Some(Value::Null) => None,
        Some(w) => {
            let most = seconds(w.get("seconds"), LONGEST_WAIT_FOR, LONGEST_WAIT_FOR);
            match (s(w, "containers").filter(|c| !c.is_empty()), most) {
                (Some(prefix), Some(most)) => Some((prefix, Duration::from_secs(most))),
                _ => {
                    return failed(format!(
                        "pod wait_for needs containers, the start of their names, \
                         and at most {LONGEST_WAIT_FOR} seconds"
                    ))
                }
            }
        }
    };
    let uid = match uid_of(as_user).await {
        Ok(Some(uid)) => uid,
        Ok(None) => return failed(format!("no user {as_user}")),
        Err(why) => return failed(why),
    };
    let host = Host {
        podman: vec![
            "runuser".into(),
            "-u".into(),
            as_user.into(),
            "--".into(),
            "env".into(),
            format!("XDG_RUNTIME_DIR=/run/user/{uid}"),
            "podman".into(),
        ],
        dir: dir.to_path_buf(),
        owner: uid,
        pause: Duration::from_secs(5),
    };
    let wanted = Wanted {
        name,
        spec,
        network,
        ip,
        healthy_within: Duration::from_secs(healthy),
        wait_for,
    };
    host.settle(&wanted, check, restart).await
}

impl Host {
    /// What Podman answered, or None when it failed or its answer was too long
    /// to read: never a part of it, and never an empty one in its place.
    async fn podman(&self, args: &[&str]) -> Option<String> {
        let (code, out, _) = self.podman_coded(args).await;
        out.ok().filter(|_| code == Some(0))
    }

    async fn podman_coded(&self, args: &[&str]) -> (Option<i32>, Result<String, String>, String) {
        let argv: Vec<String> = self
            .podman
            .iter()
            .cloned()
            .chain(args.iter().map(|a| a.to_string()))
            .collect();
        run_coded(&argv).await
    }

    fn spec_path(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.yaml"))
    }

    /// Bring the pod to `want` and its folder to its modes, or, with `check`,
    /// say what that would do.
    async fn settle(&self, want: &Wanted<'_>, check: bool, restart: bool) -> Report {
        let text = self.spec_path(want.name);
        let modes = match keep_pods_private(&self.dir, &text, self.owner, check) {
            Ok(modes) => modes,
            Err(why) => return failed(why),
        };
        let mut report = self.converge(want, check, restart).await;
        if !modes.is_empty() && report.outcome != Outcome::Failed {
            report.outcome = Outcome::Changed;
            report.diff = format!("{}; {}", report.diff, modes.join("; "));
        }
        report
    }

    async fn converge(&self, want: &Wanted<'_>, check: bool, restart: bool) -> Report {
        let fingerprint = want.fingerprint();
        let marker = self.dir.join(format!("{}.sha256", want.name));
        let own = std::fs::read_to_string(&marker).ok().as_deref() == Some(fingerprint.as_str());
        match self.podman_coded(&["pod", "exists", want.name]).await.0 {
            Some(0) => {}
            // There is no such pod, or no Podman on this host.
            Some(1 | 127) if check => return changed("would start"),
            Some(1 | 127) => return self.play(want, &fingerprint, false).await,
            // Podman's own error, or a signal: whether the pod runs is not known.
            _ => {
                return failed(
                    "podman did not say whether the pod exists, so nothing was seen; \
                     it was left as it is",
                )
            }
        }
        let Comparison {
            mut changes,
            not_compared,
            unseen,
        } = self.compare_with(want).await;
        if !unseen.is_empty() {
            return failed(format!(
                "podman did not describe {}, so nothing was seen of it; it was left as it is",
                unseen.join(", ")
            ));
        }
        if own {
            // What still differed right after this daemon played the same spec
            // is how Podman describes it, and playing it again changes nothing.
            let settled = self.settled_differences(want.name);
            changes.retain(|c| !settled.contains(&(c.what.to_string(), c.name.clone())));
        }
        if !restart && changes.is_empty() {
            if own {
                return ok("pod unchanged");
            }
            if not_compared.is_empty() {
                if check {
                    return ok("in place: the pod that runs is the one described; \
                               an apply takes it over and restarts nothing");
                }
                if let Err(why) = self.ready(want).await {
                    return failed(format!(
                        "the pod that runs is the one described, but {why}; nothing was changed"
                    ));
                }
                return match self.keep_mark(want, &fingerprint).await {
                    Ok(()) => ok("taken over: the pod that runs is the one described"),
                    Err(why) => failed(why),
                };
            }
        }
        let mut why = Vec::new();
        if restart {
            why.push("a watched resource changed".to_string());
        }
        if !changes.is_empty() {
            why.push(in_words(&changes));
        }
        if !own && !not_compared.is_empty() {
            why.push(format!("could not compare {}", not_compared.join(", ")));
        }
        let why = why.join("; ");
        if check {
            return changed(format!("would replace: {why}")).with(changes);
        }
        let mut report = self.play(want, &fingerprint, true).await;
        report.diff = format!("{} ({why})", report.diff);
        report.with(changes)
    }

    /// Start the pod, or replace the one that runs, and wait until it is
    /// ready. An image that cannot be had leaves the old pod as it is.
    async fn play(&self, want: &Wanted<'_>, fingerprint: &str, replace: bool) -> Report {
        let pod = pod_of(want.spec);
        for image in pod.iter().flat_map(images_of) {
            if self
                .podman(&["image", "exists", "--", image])
                .await
                .is_some()
            {
                continue;
            }
            let (code, _, err) = self.podman_coded(&["pull", "-q", "--", image]).await;
            if code != Some(0) {
                let words = without_pod_values(&last_line(&err, "podman pull failed"), want.spec);
                return failed_at(
                    "podman pull",
                    code,
                    format!("image {image} could not be pulled, so nothing was stopped: {words}"),
                );
            }
        }
        // The spec holds what the state's secrets render to: its owner alone
        // reads it.
        let spec_path = self.spec_path(want.name);
        if let Err(why) = write_private(&spec_path, want.spec, Some(self.owner), None) {
            return failed(why);
        }
        let mut said = if replace { "replaced" } else { "started" }.to_string();
        if replace {
            if let Some((prefix, most)) = want.wait_for {
                let seconds = most.as_secs();
                match self.wait_for(prefix, most).await {
                    Some(left) if left.is_empty() => {}
                    Some(left) => said.push_str(&format!(
                        ", with {} still running after {seconds} s",
                        left.join(", ")
                    )),
                    None => said.push_str(&format!(
                        ", after {seconds} s in which podman did not say what still runs beside it"
                    )),
                }
            }
            let grace = pod
                .as_ref()
                .and_then(|p| p["spec"]["terminationGracePeriodSeconds"].as_u64())
                .unwrap_or(STOP_GRACE)
                .min(LONGEST_STOP_GRACE);
            if !self.stop(want.name, grace).await {
                said.push_str(", after a stop that was not seen to end");
            }
        }
        // From here on the mark is not true until the new pod is ready.
        let _ = std::fs::remove_file(self.dir.join(format!("{}.sha256", want.name)));
        let path = spec_path.display().to_string();
        let ip = want.ip.map(|ip| ip.to_string());
        let mut args = vec!["kube", "play", "--replace"];
        if let Some(n) = want.network {
            args.extend(["--network", n]);
        }
        if let Some(ip) = &ip {
            args.extend(["--ip", ip.as_str()]);
        }
        args.push(path.as_str());
        let (code, _, err) = self.podman_coded(&args).await;
        if code != Some(0) {
            let words = last_line(&err, "kube play failed");
            return failed_at(
                "podman kube play",
                code,
                without_pod_values(&words, want.spec),
            );
        }
        let started = tokio::time::Instant::now();
        if let Err(why) = self.ready(want).await {
            return failed(format!("{said}, but {why}; the new pod was left as it is"));
        }
        if let Err(why) = self.keep_mark(want, fingerprint).await {
            return failed(why);
        }
        changed(format!(
            "{said}, ready after {} s",
            started.elapsed().as_secs()
        ))
    }

    /// Record that the pod which runs is the one described, and what Podman
    /// describes otherwise although it was just played.
    async fn keep_mark(&self, want: &Wanted<'_>, fingerprint: &str) -> Result<(), String> {
        let seen = self.compare_with(want).await;
        if !seen.unseen.is_empty() {
            return Err(format!(
                "podman did not describe {}, so the pod was not recorded as the one described",
                seen.unseen.join(", ")
            ));
        }
        let settled: Vec<(String, String)> = seen
            .changes
            .into_iter()
            .map(|c| (c.what.to_string(), c.name))
            .collect();
        let keep = |file: String, text: &str| write_private(&self.dir.join(file), text, None, None);
        let settled = serde_json::to_string(&settled).unwrap_or_else(|_| "[]".into());
        keep(format!("{}.settled.json", want.name), &settled)
            .and_then(|_| keep(format!("{}.sha256", want.name), fingerprint))
            .map_err(|e| format!("record fingerprint: {e}"))
    }

    fn settled_differences(&self, name: &str) -> BTreeSet<(String, String)> {
        std::fs::read_to_string(self.dir.join(format!("{name}.settled.json")))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    /// Wait until no container whose name starts with `prefix` runs, for
    /// `most` at most. The names of those that still run then, or None when
    /// Podman does not say.
    async fn wait_for(&self, prefix: &str, most: Duration) -> Option<Vec<String>> {
        let deadline = tokio::time::Instant::now() + most;
        loop {
            let out = self.podman(&["ps", "--format", "{{.Names}}"]).await;
            let left: Option<Vec<String>> = out.map(|out| {
                out.lines()
                    .map(str::trim)
                    .filter(|n| n.starts_with(prefix))
                    .map(str::to_string)
                    .collect()
            });
            let ended = left.as_ref().is_some_and(Vec::is_empty);
            if ended || tokio::time::Instant::now() >= deadline {
                return left;
            }
            tokio::time::sleep(self.pause).await;
        }
    }

    /// Stop the pod's containers and then the pod. A pod stopped whole loses
    /// its network while its containers still close their connections, and the
    /// rootless network process then keeps the other ends open. Judged by
    /// what still runs: Podman 4.9 stops them and exits 125 all the same.
    async fn stop(&self, name: &str, grace: u64) -> bool {
        let grace = grace.to_string();
        let grace = grace.as_str();
        let running = self.running_containers(name).await.unwrap_or_default();
        if !running.is_empty() {
            let mut args = vec!["stop", "-t", grace];
            args.extend(running.iter().map(String::as_str));
            self.podman(&args).await;
        }
        let left = self.running_containers(name).await;
        let stopped = left.is_some_and(|left| left.is_empty());
        self.podman(&["pod", "stop", "-t", grace, name]).await;
        stopped
    }

    /// The pod's containers that run, or None when Podman does not say.
    async fn running_containers(&self, name: &str) -> Option<Vec<String>> {
        let filter = format!("pod={name}");
        let format = "{{.Names}} {{.IsInfra}}";
        let out = self
            .podman(&["ps", "--filter", &filter, "--format", format])
            .await?;
        let running = out
            .lines()
            .filter_map(|l| l.trim().strip_suffix(" false"))
            .map(str::to_string)
            .collect();
        Some(running)
    }

    /// Wait until each container runs and answers its readiness probe at two
    /// looks in a row. Err says what did not.
    async fn ready(&self, want: &Wanted<'_>) -> Result<(), String> {
        let Some(pod) = pod_of(want.spec) else {
            return Ok(());
        };
        let deadline = tokio::time::Instant::now() + want.healthy_within;
        let mut good = 0;
        loop {
            match self.not_ready(want.name, &pod).await {
                None => good += 1,
                Some(why) if tokio::time::Instant::now() >= deadline => {
                    return Err(format!("{why} within {} s", want.healthy_within.as_secs()))
                }
                Some(_) => good = 0,
            }
            if good == 2 {
                return Ok(());
            }
            tokio::time::sleep(self.pause).await;
        }
    }

    /// The first container of `pod` that does not run or does not answer.
    async fn not_ready(&self, name: &str, pod: &Value) -> Option<String> {
        for c in list(&pod["spec"]["containers"]) {
            let short = s(c, "name").unwrap_or("");
            let full = format!("{name}-{short}");
            let seen = self.inspect("container", &full).await;
            if seen.is_null() {
                return Some(format!("podman did not describe container {short}"));
            }
            if seen["State"]["Running"].as_bool() != Some(true) {
                return Some(format!("container {short} did not run"));
            }
            let pid = seen["State"]["Pid"].as_u64().unwrap_or(0);
            let Some(probe) = probe_of(c, pid, &full) else {
                continue;
            };
            let answered = match probe {
                Probe::Http(argv) => {
                    let (okay, code, _) = run(&argv).await;
                    let code = code.ok().and_then(|code| code.trim().parse::<u16>().ok());
                    okay && matches!(code, Some(200..=399))
                }
                Probe::Tcp(argv) => run(&argv).await.0,
                // Ended after 10 seconds, so that none is left behind at each look.
                Probe::Exec(argv) => {
                    let bounded: Vec<String> = ["timeout", "-k", "5", "10"]
                        .map(str::to_string)
                        .into_iter()
                        .chain(self.podman.iter().cloned())
                        .chain(argv)
                        .collect();
                    run(&bounded).await.0
                }
            };
            if !answered {
                return Some(format!(
                    "container {short} did not answer its readiness probe"
                ));
            }
        }
        None
    }

    /// Podman's own description of one object, or null.
    async fn inspect(&self, kind: &str, name: &str) -> Value {
        let Some(out) = self.podman(&[kind, "inspect", "--", name]).await else {
            return Value::Null;
        };
        // An object or, by Podman's version, a list of one.
        match serde_json::from_str::<Value>(&out) {
            Ok(Value::Array(mut a)) if !a.is_empty() => a.swap_remove(0),
            Ok(v @ Value::Object(_)) => v,
            _ => Value::Null,
        }
    }

    async fn compare_with(&self, want: &Wanted<'_>) -> Comparison {
        let Some(pod) = pod_of(want.spec) else {
            return Comparison {
                not_compared: vec!["a spec that is not one Pod".into()],
                ..Comparison::default()
            };
        };
        let mut running = Running {
            pod: self.inspect("pod", want.name).await,
            ..Running::default()
        };
        let infra = s(&running.pod, "InfraContainerID").unwrap_or("");
        let names: Vec<String> = list(&running.pod["Containers"])
            .filter(|c| s(c, "Id") != Some(infra))
            .filter_map(|c| s(c, "Name").map(str::to_string))
            .collect();
        for name in names {
            let seen = self.inspect("container", &name).await;
            running.containers.insert(name, seen);
        }
        if want.ip.is_some() {
            // The infra container holds the pod's network.
            let seen = self.inspect("container", infra).await;
            let on = &seen["NetworkSettings"]["Networks"][want.network.unwrap_or("")];
            running.address = seen
                .is_object()
                .then(|| s(on, "IPAddress").unwrap_or("").to_string());
        }
        for id in running.containers.values().filter_map(image_id) {
            if !running.images.contains_key(id) {
                let image = self.inspect("image", id).await;
                running.images.insert(id.to_string(), image);
            }
        }
        for image in images_of(&pod) {
            if let Some(id) = s(&self.inspect("image", image).await, "Id") {
                running.held.insert(image.to_string(), bare(id).to_string());
            }
        }
        let pid = running
            .containers
            .values()
            .find_map(|c| c["State"]["Pid"].as_u64().filter(|p| *p > 0));
        for sysctl in list(&pod["spec"]["securityContext"]["sysctls"]) {
            let (Some(key), Some(pid)) = (s(sysctl, "name"), pid) else {
                continue;
            };
            let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
            if !key.starts_with("net.") || key.contains("..") || !key.chars().all(plain) {
                continue;
            }
            let path = format!("/proc/sys/{}", key.replace('.', "/"));
            let (okay, out, _) = run(&in_network_of(pid, &["cat", &path])).await;
            if let (true, Ok(out)) = (okay, out) {
                running.sysctls.insert(key.into(), out.trim().into());
            }
        }
        compare(&pod, want, &running)
    }
}

/// `spec` as the one Pod it describes, or None.
fn pod_of(spec: &str) -> Option<Value> {
    use serde::Deserialize;
    let mut pods = Vec::new();
    for document in serde_yaml::Deserializer::from_str(spec) {
        match Value::deserialize(document) {
            Ok(Value::Null) => {}
            Ok(v) => pods.push(v),
            Err(_) => return None,
        }
    }
    match pods.pop() {
        Some(v) if pods.is_empty() && s(&v, "kind") == Some("Pod") => Some(v),
        _ => None,
    }
}

fn list(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

fn images_of(pod: &Value) -> impl Iterator<Item = &str> {
    list(&pod["spec"]["containers"]).filter_map(|c| s(c, "image"))
}

fn bare(id: &str) -> &str {
    id.strip_prefix("sha256:").unwrap_or(id)
}

fn image_id(container: &Value) -> Option<&str> {
    s(container, "Image").map(bare)
}

fn last_line(err: &str, otherwise: &str) -> String {
    err.lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or(otherwise)
        .to_string()
}

/// `argv` in the network namespace of `pid`, for 5 seconds at most.
fn in_network_of(pid: u64, argv: &[&str]) -> Vec<String> {
    let pid = pid.to_string();
    ["timeout", "5", "nsenter", "-t", pid.as_str(), "-n"]
        .iter()
        .chain(argv)
        .map(|w| w.to_string())
        .collect()
}

enum Probe {
    /// Answers the HTTP status on stdout.
    Http(Vec<String>),
    Tcp(Vec<String>),
    /// Podman's own words.
    Exec(Vec<String>),
}

/// The readiness probe of the spec's container `c`, asked from inside the
/// pod's network, where a port needs no publishing.
fn probe_of(c: &Value, pid: u64, full_name: &str) -> Option<Probe> {
    let probe = c.get("readinessProbe")?;
    let port_of = |v: &Value| match v {
        Value::Number(n) => n.as_u64(),
        Value::String(name) => name.parse().ok().or_else(|| {
            list(&c["ports"])
                .find(|p| s(p, "name") == Some(name.as_str()))
                .and_then(|p| p["containerPort"].as_u64())
        }),
        _ => None,
    };
    if let Some(http) = probe.get("httpGet") {
        let scheme = match s(http, "scheme") {
            Some(x) if x.eq_ignore_ascii_case("https") => "https",
            _ => "http",
        };
        let path = s(http, "path").unwrap_or("/").trim_start_matches('/');
        let url = format!("{scheme}://127.0.0.1:{}/{path}", port_of(&http["port"])?);
        return Some(Probe::Http(in_network_of(
            pid,
            &[
                "curl",
                "-gsk",
                "-m",
                "4",
                "-o",
                "/dev/null",
                "-w",
                "%{http_code}",
                &url,
            ],
        )));
    }
    if let Some(tcp) = probe.get("tcpSocket") {
        let open = format!("exec 3<>/dev/tcp/127.0.0.1/{}", port_of(&tcp["port"])?);
        return Some(Probe::Tcp(in_network_of(pid, &["bash", "-c", &open])));
    }
    let command: Vec<String> = list(&probe["exec"]["command"])
        .filter_map(|w| w.as_str().map(str::to_string))
        .collect();
    (!command.is_empty()).then(|| {
        let words = ["exec".to_string(), full_name.to_string()];
        Probe::Exec(words.into_iter().chain(command).collect())
    })
}

fn change(what: &'static str, name: impl Into<String>, change: &'static str) -> Change {
    Change {
        what,
        name: name.into(),
        change,
        from: None,
        to: None,
    }
}

/// The differences between two maps, each named by `name`. Their values are
/// given only with `show`.
fn compare_maps(
    what: &'static str,
    name: impl Fn(&str) -> String,
    wanted: &BTreeMap<String, String>,
    running: &BTreeMap<String, String>,
    show: bool,
    out: &mut Vec<Change>,
) {
    let shown = |v: Option<&String>| v.filter(|_| show).cloned();
    let keys: BTreeSet<&String> = wanted.keys().chain(running.keys()).collect();
    for key in keys {
        let (to, from) = (wanted.get(key), running.get(key));
        let kind = match (from, to) {
            (None, _) => "added",
            (_, None) => "removed",
            (a, b) if a != b => "changed",
            _ => continue,
        };
        out.push(Change {
            from: shown(from),
            to: shown(to),
            ..change(what, name(key), kind)
        });
    }
}

/// The keys of `v` this file neither compares nor knows to change nothing in
/// a pod that runs.
fn unknown_keys(v: &Value, known: &[&str], of: &str, out: &mut Vec<String>) {
    for key in v.as_object().into_iter().flat_map(|o| o.keys()) {
        if !known.contains(&key.as_str()) {
            out.push(format!("{key} of {of}"));
        }
    }
}

/// What differs between the Pod the state describes and the one that runs.
fn compare(pod: &Value, want: &Wanted<'_>, running: &Running) -> Comparison {
    let mut out = Comparison::default();
    if !running.pod.is_object() {
        out.unseen.push("the pod".into());
        return out;
    }
    let spec = &pod["spec"];
    if s(&pod["metadata"], "name") != Some(want.name) {
        out.not_compared
            .push("a spec that names another pod".into());
    }
    unknown_keys(
        &pod["metadata"],
        &["name", "labels", "annotations", "creationTimestamp"],
        "the pod's metadata",
        &mut out.not_compared,
    );
    unknown_keys(
        spec,
        &[
            "containers",
            "volumes",
            "hostAliases",
            "hostNetwork",
            "securityContext",
            // Used when the pod is stopped; it changes nothing while it runs.
            "terminationGracePeriodSeconds",
        ],
        "the pod",
        &mut out.not_compared,
    );
    unknown_keys(
        &spec["securityContext"],
        &["sysctls"],
        "the pod's securityContext",
        &mut out.not_compared,
    );
    compare_pod(pod, want, running, &mut out);

    let mut described = BTreeSet::new();
    for c in list(&spec["containers"]) {
        let short = s(c, "name").unwrap_or("");
        let full = format!("{}-{short}", want.name);
        described.insert(full.clone());
        match running.containers.get(&full) {
            None => out.changes.push(change("container", short, "added")),
            Some(Value::Null) => out.unseen.push(format!("container {short}")),
            Some(seen) => compare_container(c, short, seen, spec, running, &mut out),
        }
    }
    let prefix = format!("{}-", want.name);
    for full in running.containers.keys() {
        if !described.contains(full) {
            let short = full.strip_prefix(&prefix).unwrap_or(full);
            out.changes.push(change("container", short, "removed"));
        }
    }
    out
}

/// What the pod as a whole holds: labels, annotations, network, host names,
/// ports and sysctls.
fn compare_pod(pod: &Value, want: &Wanted<'_>, running: &Running, out: &mut Comparison) {
    let spec = &pod["spec"];
    let infra = &running.pod["InfraConfig"];

    let text = |v: &Value| match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let labels = |v: &Value| -> BTreeMap<String, String> {
        v.as_object()
            .into_iter()
            .flatten()
            .map(|(k, v)| (k.clone(), text(v)))
            .collect()
    };
    let wanted_labels = labels(&pod["metadata"]["labels"]);
    let mut running_labels = labels(&running.pod["Labels"]);
    // Labels others put on the pod are not the state's.
    running_labels.retain(|k, _| wanted_labels.contains_key(k));
    let plain = |k: &str| k.to_string();
    compare_maps(
        "label",
        plain,
        &wanted_labels,
        &running_labels,
        true,
        &mut out.changes,
    );

    for (key, value) in pod["metadata"]["annotations"]
        .as_object()
        .into_iter()
        .flatten()
    {
        if key != INFRA_NAME {
            out.not_compared.push(format!("annotation {key}"));
            continue;
        }
        let infra_id = s(&running.pod, "InfraContainerID");
        let is = list(&running.pod["Containers"])
            .find(|c| infra_id.is_some() && s(c, "Id") == infra_id)
            .and_then(|c| s(c, "Name"))
            .unwrap_or("");
        let asked = text(value);
        if asked != is {
            out.changes.push(Change {
                from: Some(is.to_string()),
                to: Some(asked.clone()),
                ..change("infra container", asked, "changed")
            });
        }
    }

    let on: Vec<&str> = if infra["HostNetwork"].as_bool() == Some(true) {
        vec!["host"]
    } else {
        list(&infra["Networks"]).filter_map(Value::as_str).collect()
    };
    let network = if spec["hostNetwork"].as_bool() == Some(true) {
        "host"
    } else {
        want.network.unwrap_or(KUBE_NETWORK)
    };
    if on != [network] {
        out.changes.push(Change {
            from: Some(on.join(", ")),
            to: Some(network.to_string()),
            ..change("network", network, "changed")
        });
    }
    if let Some(ip) = want.ip.map(|ip| ip.to_string()) {
        match &running.address {
            None => out.unseen.push("the pod's address".into()),
            Some(is) if *is != ip => out.changes.push(Change {
                from: Some(is.clone()),
                to: Some(ip.clone()),
                ..change("address", ip, "changed")
            }),
            Some(_) => {}
        }
    }

    // Podman writes one entry for each name, or one for all names of an
    // address, joined by `;`.
    let entry = |names: &str, ip: &str| -> Vec<String> {
        names.split(';').map(|n| format!("{n}:{ip}")).collect()
    };
    let wanted_hosts: BTreeSet<String> = list(&spec["hostAliases"])
        .flat_map(|a| {
            let ip = s(a, "ip").unwrap_or("");
            list(&a["hostnames"])
                .filter_map(Value::as_str)
                .flat_map(|h| entry(h, ip))
                .collect::<Vec<_>>()
        })
        .collect();
    let running_hosts: BTreeSet<String> = list(&infra["HostAdd"])
        .filter_map(Value::as_str)
        .filter_map(|e| e.split_once(':'))
        .flat_map(|(names, ip)| entry(names, ip))
        .collect();
    compare_sets(
        "host alias",
        &wanted_hosts,
        &running_hosts,
        &mut out.changes,
    );

    let any = |ip: Option<&str>| match ip {
        None | Some("") => "0.0.0.0".to_string(),
        Some(ip) => ip.to_string(),
    };
    let wanted_ports: BTreeSet<String> = list(&spec["containers"])
        .flat_map(|c| list(&c["ports"]))
        .filter_map(|p| {
            let host = p["hostPort"].as_u64()?;
            let protocol = s(p, "protocol").unwrap_or("tcp").to_ascii_lowercase();
            let ip = any(s(p, "hostIP"));
            Some(format!("{ip}:{host}->{}/{protocol}", p["containerPort"]))
        })
        .collect();
    let running_ports: BTreeSet<String> = infra["PortBindings"]
        .as_object()
        .into_iter()
        .flatten()
        .flat_map(|(inside, bindings)| {
            list(bindings)
                .map(|b| {
                    let ip = any(s(b, "HostIp"));
                    format!("{ip}:{}->{inside}", s(b, "HostPort").unwrap_or(""))
                })
                .collect::<Vec<_>>()
        })
        .collect();
    compare_sets("port", &wanted_ports, &running_ports, &mut out.changes);

    for sysctl in list(&spec["securityContext"]["sysctls"]) {
        let (Some(key), to) = (s(sysctl, "name"), text(&sysctl["value"])) else {
            continue;
        };
        match running.sysctls.get(key) {
            Some(from) if *from == to => {}
            Some(from) => out.changes.push(Change {
                from: Some(from.clone()),
                to: Some(to),
                ..change("sysctl", key, "changed")
            }),
            None => out.not_compared.push(format!("sysctl {key}")),
        }
    }
}

fn compare_sets(
    what: &'static str,
    wanted: &BTreeSet<String>,
    running: &BTreeSet<String>,
    out: &mut Vec<Change>,
) {
    out.extend(
        wanted
            .difference(running)
            .map(|n| change(what, n.as_str(), "added")),
    );
    out.extend(
        running
            .difference(wanted)
            .map(|n| change(what, n.as_str(), "removed")),
    );
}

fn compare_container(
    c: &Value,
    short: &str,
    seen: &Value,
    spec: &Value,
    running: &Running,
    out: &mut Comparison,
) {
    unknown_keys(
        c,
        &[
            "name",
            "image",
            "command",
            "args",
            "env",
            "ports",
            "volumeMounts",
            "stdin",
            "tty",
            // Podman does not act on it; this daemon asks it.
            "readinessProbe",
        ],
        short,
        &mut out.not_compared,
    );
    if seen["State"]["Running"].as_bool() != Some(true) {
        out.changes.push(Change {
            from: Some(s(&seen["State"], "Status").unwrap_or("not running").into()),
            to: Some("running".into()),
            ..change("container", short, "changed")
        });
    }

    // The image: the one it was started from against the one this host holds
    // under the spec's name. A name this host does not hold is compared as one.
    let wanted_image = s(c, "image").unwrap_or("");
    let running_image = s(seen, "ImageName").unwrap_or("");
    let id = image_id(seen).unwrap_or("");
    let same = match running.held.get(wanted_image) {
        Some(held) => held == id,
        None => wanted_image == running_image,
    };
    if !same {
        let from = if wanted_image == running_image {
            format!("{running_image}, an older build of it")
        } else {
            running_image.to_string()
        };
        out.changes.push(Change {
            from: Some(from),
            to: Some(wanted_image.to_string()),
            ..change("image", short, "changed")
        });
    }

    let image = running
        .images
        .get(id)
        .map(|i| &i["Config"])
        .filter(|config| config.is_object());
    let pairs = |v: &Value| -> BTreeMap<String, String> {
        list(v)
            .filter_map(|e| e.as_str()?.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    };
    let mut wanted_env = BTreeMap::new();
    for e in list(&c["env"]) {
        let Some(name) = s(e, "name") else { continue };
        if e.get("valueFrom").is_some() {
            out.not_compared
                .push(format!("environment {name} of {short}"));
        }
        let value = match e.get("value") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(v)) => v.clone(),
            Some(v) => v.to_string(),
        };
        wanted_env.insert(name.to_string(), value);
    }
    let from_image = image.map(|i| pairs(&i["Env"])).unwrap_or_default();
    let mut running_env = pairs(&seen["Config"]["Env"]);
    // What the image or the engine set is not the state's to remove.
    running_env.retain(|k, v| {
        wanted_env.contains_key(k)
            || !(ENGINE_ENV.contains(&k.as_str()) || from_image.get(k).is_some_and(|i| *i == *v))
    });
    compare_maps(
        "environment",
        |k| format!("{short}: {k}"),
        &wanted_env,
        &running_env,
        false,
        &mut out.changes,
    );

    let words = |v: &Value| -> Vec<String> {
        match v {
            Value::String(one) => vec![one.clone()],
            v => list(v)
                .filter_map(|w| w.as_str().map(str::to_string))
                .collect(),
        }
    };
    match image {
        None => out.unseen.push(format!("the image of {short}")),
        Some(image) => {
            compare_user(short, seen, spec, c, image, out);
            let (command, args) = (words(&c["command"]), words(&c["args"]));
            let mut argv = if command.is_empty() {
                words(&image["Entrypoint"])
            } else {
                command.clone()
            };
            if args.is_empty() && command.is_empty() {
                argv.extend(words(&image["Cmd"]));
            } else {
                argv.extend(args);
            }
            let mut runs = words(&seen["Path"]);
            runs.extend(words(&seen["Args"]));
            if argv != runs {
                out.changes.push(change("command", short, "changed"));
            }
        }
    }
    for (key, field) in [("stdin", "OpenStdin"), ("tty", "Tty")] {
        if c[key].as_bool().unwrap_or(false) != seen["Config"][field].as_bool().unwrap_or(false) {
            out.changes.push(change(key, short, "changed"));
        }
    }
    compare_settings(c, short, seen, spec, out);
    compare_mounts(c, short, seen, &spec["volumes"], out);
}

/// The user the container runs as, when the spec leaves it to the image.
fn compare_user(
    short: &str,
    seen: &Value,
    spec: &Value,
    c: &Value,
    image: &Value,
    out: &mut Comparison,
) {
    if !c["securityContext"].is_null() || pod_sets_users(spec) {
        return;
    }
    let user = |config: &Value| match s(config, "User").unwrap_or("") {
        "" | "0" | "0:0" | "root" | "root:root" => "root".to_string(),
        user => user.to_string(),
    };
    let (from, to) = (user(&seen["Config"]), user(image));
    if from != to {
        out.changes.push(Change {
            from: Some(from),
            to: Some(to),
            ..change("user", short, "changed")
        });
    }
}

/// Whether the pod's own securityContext holds more than sysctls. It is then
/// not compared, and may set the user and the groups of each container.
fn pod_sets_users(spec: &Value) -> bool {
    spec["securityContext"]
        .as_object()
        .is_some_and(|own| own.keys().any(|k| k != "sysctls"))
}

/// What the running container holds and the spec does not name. A part the
/// spec does name is among those not compared, and is not called removed.
fn compare_settings(c: &Value, short: &str, seen: &Value, spec: &Value, out: &mut Comparison) {
    let host = &seen["HostConfig"];
    if !host.is_object() {
        out.not_compared.push(format!("the settings of {short}"));
        return;
    }
    let on = |v: &Value| v.as_bool() == Some(true);
    let filled = |field: &str| match &host[field] {
        Value::Array(a) => !a.is_empty(),
        Value::String(t) => !t.is_empty(),
        Value::Number(n) => n.as_f64().is_some_and(|n| n > 0.0),
        Value::Bool(b) => *b,
        _ => false,
    };
    let own = &c["securityContext"];
    let mut beyond = BTreeSet::new();
    match (filled("Privileged"), on(&own["privileged"])) {
        (true, false) => {
            beyond.insert("privileged");
        }
        (false, true) => {
            out.changes
                .push(change("setting", format!("{short}: privileged"), "added"))
        }
        _ => {}
    }
    if own.is_null() {
        for (field, name) in [
            ("CapAdd", "added capabilities"),
            ("CapDrop", "dropped capabilities"),
            ("SecurityOpt", "security options"),
            ("ReadonlyRootfs", "read-only root"),
        ] {
            if filled(field) {
                beyond.insert(name);
            }
        }
    }
    if !pod_sets_users(spec) && filled("GroupAdd") {
        beyond.insert("more groups");
    }
    // A device the spec mounts is compared as a mount.
    let mounted = |device: &Value| {
        let at = s(device, "PathInContainer");
        list(&c["volumeMounts"]).any(|m| s(m, "mountPath") == at)
    };
    if list(&host["Devices"]).any(|d| !mounted(d)) {
        beyond.insert("devices");
    }
    for (field, asked, name) in [
        ("PidMode", "hostPID", "the host's processes"),
        ("IpcMode", "hostIPC", "the host's shared memory"),
    ] {
        if s(host, field) == Some("host") && !on(&spec[asked]) {
            beyond.insert(name);
        }
    }
    if c["resources"].is_null() {
        for (field, name) in [
            ("Memory", "memory limit"),
            ("MemoryReservation", "memory request"),
            ("NanoCpus", "CPU limit"),
            ("CpuQuota", "CPU limit"),
            ("CpusetCpus", "CPU limit"),
            ("CpuShares", "CPU request"),
        ] {
            if filled(field) {
                beyond.insert(name);
            }
        }
    }
    out.changes.extend(
        beyond
            .into_iter()
            .map(|name| change("setting", format!("{short}: {name}"), "removed")),
    );
}

fn compare_mounts(c: &Value, short: &str, seen: &Value, volumes: &Value, out: &mut Comparison) {
    let trimmed = |p: &str| match p.trim_end_matches('/') {
        "" => "/".to_string(),
        p => p.to_string(),
    };
    let access = |read_only: bool| if read_only { "read-only" } else { "read-write" };
    let mut wanted = BTreeMap::new();
    let mut propagation = BTreeMap::new();
    for m in list(&c["volumeMounts"]) {
        let (Some(at), Some(name)) = (s(m, "mountPath").map(trimmed), s(m, "name")) else {
            continue;
        };
        let volume = list(volumes).find(|v| s(v, "name") == Some(name));
        let source = volume.and_then(|v| {
            s(&v["hostPath"], "path")
                .map(trimmed)
                .or_else(|| s(&v["persistentVolumeClaim"], "claimName").map(str::to_string))
        });
        let known = ["name", "mountPath", "readOnly", "mountPropagation"];
        unknown_keys(
            m,
            &known,
            &format!("mount {at} of {short}"),
            &mut out.not_compared,
        );
        match source {
            Some(source) => {
                let read_only = m["readOnly"].as_bool().unwrap_or(false);
                propagation.insert(at.clone(), s(m, "mountPropagation").map(str::to_string));
                wanted.insert(at, format!("{source}, {}", access(read_only)));
            }
            None => out.not_compared.push(format!("mount {at} of {short}")),
        }
    }
    let mut running = BTreeMap::new();
    for m in list(&seen["Mounts"]) {
        let at = trimmed(s(m, "Destination").unwrap_or(""));
        let volume = s(m, "Type") == Some("volume");
        let name = s(m, "Name").unwrap_or("");
        // The image's own volumes: Podman makes one with a random name.
        let anonymous = volume && name.len() == 64 && name.chars().all(|c| c.is_ascii_hexdigit());
        if anonymous && !wanted.contains_key(&at) {
            continue;
        }
        let source = if volume {
            name.to_string()
        } else {
            trimmed(s(m, "Source").unwrap_or(""))
        };
        let writable = m["RW"].as_bool().unwrap_or(true);
        if let Some(Some(asked)) = propagation.get(&at) {
            let is = s(m, "Propagation").unwrap_or("");
            let same = match asked.as_str() {
                "HostToContainer" => matches!(is, "rslave" | "slave"),
                "Bidirectional" => matches!(is, "rshared" | "shared"),
                _ => matches!(is, "" | "rprivate" | "private"),
            };
            if !same {
                out.changes.push(change(
                    "mount propagation",
                    format!("{short}: {at}"),
                    "changed",
                ));
            }
        }
        running.insert(at, format!("{source}, {}", access(!writable)));
    }
    compare_maps(
        "mount",
        |at| format!("{short}: {at}"),
        &wanted,
        &running,
        true,
        &mut out.changes,
    );
}

/// The differences in one line: an image with both names, all else by name.
fn in_words(changes: &[Change]) -> String {
    let mut words: Vec<String> = changes
        .iter()
        .take(NAMED_IN_A_LINE)
        .map(|c| match (c.what, &c.from, &c.to) {
            ("image", Some(from), Some(to)) => format!("image of {}: {from} -> {to}", c.name),
            _ => format!("{} {} {}", c.what, c.name, c.change),
        })
        .collect();
    if changes.len() > NAMED_IN_A_LINE {
        words.push(format!("{} more", changes.len() - NAMED_IN_A_LINE));
    }
    words.join("; ")
}

#[cfg(test)]
#[path = "edge_pod_tests.rs"]
mod tests;
