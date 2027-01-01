// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Whether a pod is healthy, before an apply goes on to its next host
//! (ADR-157 Update `values-per-server-2026-12-23`, V5).
//!
//! The wait is a guarded `command` the orchestrator adds after each `pod`
//! resource of the state it sends, so every edge daemon that applies states
//! can run it. A daemon that waits by itself is given the same limit as
//! `healthy_within`; the command then finds the pod healthy.

use serde_json::{json, Value};

/// How long a pod may take to become healthy when its resource names no
/// `healthy_within_seconds`.
const DEFAULT_SECONDS: u64 = 300;

/// The longest all pods of one state may take together: less than one host's
/// apply may last, so the host's own answer says which pod is not healthy.
pub const MOST_SECONDS: u64 = 480;

/// The longest `healthy_within` an edge daemon takes.
const DAEMON_MOST_SECONDS: u64 = 300;

/// The shortest wait a resource may name.
const LEAST_SECONDS: u64 = 10;

/// Arguments: the pod, its user, an address or nothing, and the limit in
/// seconds; 0 looks once and does not wait. Healthy is: every container of the
/// pod runs, none is unhealthy or starting, and the address answers 200; and
/// the same again five seconds later, so a pod that starts and falls over is
/// not taken for a healthy one.
const LOOK: &str = r#"pod=$1 user=$2 url=$3 limit=$4
healthy() {
  why='podman did not answer'
  uid=$(id -u "$user") || return 1
  rows=$(runuser -u "$user" -- env "XDG_RUNTIME_DIR=/run/user/$uid" podman ps --all --filter "pod=$pod" --format '{{.State}} {{.Status}}') || return 1
  why='it has no container'
  [ -n "$rows" ] || return 1
  why='a container does not run, is still starting or is unhealthy'
  while read -r state rest; do
    [ "$state" = running ] || return 1
    case $rest in *'(unhealthy)'* | *'(starting)'*) return 1 ;; esac
  done <<<"$rows"
  [ -n "$url" ] || return 0
  why="$url did not answer 200"
  [ "$(curl --silent --output /dev/null --max-time 5 --write-out '%{http_code}' "$url")" = 200 ]
}
until healthy && sleep 5 && healthy; do
  if [ "$SECONDS" -ge "$limit" ]; then
    echo "pod $pod is not healthy after $limit s: $why" >&2
    exit 1
  fi
  sleep 2
done
"#;

fn is_pod(resource: &Value) -> bool {
    resource.get("kind").and_then(Value::as_str) == Some("pod")
}

/// The limit a pod's resource names, under either name.
fn limit(resource: &Value) -> Option<u64> {
    let named = resource.get("healthy_within_seconds");
    named
        .or_else(|| resource.get("healthy_within"))
        .and_then(Value::as_u64)
}

/// What the id of a pod's wait has after the pod's own.
const WAIT: &str = ":healthy";

/// The id of the pod whose wait `id` is.
pub fn waits_for(id: &str) -> Option<&str> {
    id.strip_suffix(WAIT)
}

/// What is wrong with how `resources` name their pods' health.
pub fn problems(resources: &[Value]) -> Vec<String> {
    let mut p = Vec::new();
    let mut named = 0;
    let mut unnamed = 0;
    for (i, r) in resources.iter().enumerate() {
        let at = format!("spec.resources[{i}]");
        let within = r.get("healthy_within_seconds");
        let url = r.get("health_url");
        if !is_pod(r) {
            if within.is_some() || url.is_some() {
                p.push(format!(
                    "{at}: only a pod takes healthy_within_seconds and health_url"
                ));
            }
            continue;
        }
        if within.is_some() && r.get("healthy_within").is_some() {
            p.push(format!(
                "{at} (pod): name healthy_within_seconds or healthy_within, not both"
            ));
        }
        match within.map(Value::as_u64) {
            None => match limit(r) {
                Some(s) => named += s,
                None => unnamed += 1,
            },
            Some(Some(s)) if (LEAST_SECONDS..=MOST_SECONDS).contains(&s) => named += s,
            Some(_) => p.push(format!(
                "{at} (pod): healthy_within_seconds must be a whole number from {LEAST_SECONDS} to {MOST_SECONDS}"
            )),
        }
        let own =
            |u: &str| u.starts_with("http://127.0.0.1:") || u.starts_with("http://localhost:");
        if url.is_some_and(|u| !u.as_str().is_some_and(own)) {
            p.push(format!(
                "{at} (pod): health_url must be on the host itself, http://127.0.0.1:PORT/PATH"
            ));
        }
    }
    if named + unnamed * LEAST_SECONDS > MOST_SECONDS {
        p.push(format!(
            "spec.resources: the pods may take at most {MOST_SECONDS} seconds together to become healthy"
        ));
    }
    p
}

/// `state`, as `host.apply` takes it, with a wait after each pod until it is
/// healthy. Pods that name no limit share what the others leave.
pub fn with_waits(mut state: Value) -> Value {
    let Some(resources) = state.get_mut("resources").and_then(Value::as_array_mut) else {
        return state;
    };
    let pods = || resources.iter().filter(|r| is_pod(r));
    let named: u64 = pods().filter_map(limit).sum();
    let unnamed = pods().filter(|r| limit(r).is_none()).count() as u64;
    let share = (MOST_SECONDS.saturating_sub(named) / unnamed.max(1)).min(DEFAULT_SECONDS);
    let mut waiting = Vec::with_capacity(resources.len());
    for mut r in resources.drain(..) {
        let wait = is_pod(&r).then(|| {
            let within = limit(&r).unwrap_or(share);
            if let Some(pod) = r.as_object_mut() {
                pod.entry("healthy_within")
                    .or_insert_with(|| json!(within.min(DAEMON_MOST_SECONDS)));
            }
            let text = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            let look = |seconds: u64| {
                json!([
                    "bash",
                    "-c",
                    LOOK,
                    "pod-health",
                    text("name"),
                    text("user"),
                    text("health_url"),
                    seconds.to_string(),
                ])
            };
            json!({
                "id": format!("{}{WAIT}", text("id")),
                "kind": "command",
                "unless": look(0),
                "run": look(within),
            })
        });
        waiting.push(r);
        waiting.extend(wait);
    }
    *resources = waiting;
    state
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pod(id: &str, more: Value) -> Value {
        let mut r =
            json!({ "id": id, "kind": "pod", "name": id, "user": "aegis", "spec": "kind: Pod" });
        r.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        r
    }

    fn sent(resources: Vec<Value>) -> Vec<Value> {
        let state = with_waits(json!({ "resources": resources, "continue_on_failure": false }));
        assert_eq!(state["continue_on_failure"], false);
        state["resources"].as_array().unwrap().clone()
    }

    #[test]
    fn a_wait_follows_each_pod_and_nothing_else() {
        let motd = json!({ "id": "motd", "kind": "file", "path": "/etc/motd", "content": "hi" });
        let url = "http://127.0.0.1:8080/health";
        let core = pod(
            "core",
            json!({ "health_url": url, "healthy_within_seconds": 200 }),
        );

        let resources = sent(vec![motd.clone(), core.clone(), motd.clone()]);

        assert_eq!(resources.len(), 4);
        assert_eq!(resources[0], motd);
        let mut told = core.clone();
        told["healthy_within"] = json!(200);
        assert_eq!(resources[1], told, "the daemon is given the same limit");
        let wait = &resources[2];
        assert_eq!(wait["id"], "core:healthy");
        assert_eq!(wait["kind"], "command");
        let args = |k: &str| wait[k].as_array().unwrap()[4..].to_vec();
        assert_eq!(
            args("run"),
            [json!("core"), json!("aegis"), json!(url), json!("200")]
        );
        assert_eq!(
            args("unless")[3],
            "0",
            "the guard looks once and never waits"
        );
        assert_eq!(resources[3], motd);
    }

    #[test]
    fn pods_that_name_no_limit_share_what_is_left() {
        let limit = |r: &Value| r["run"].as_array().unwrap()[7].clone();
        assert_eq!(limit(&sent(vec![pod("a", json!({}))])[1]), "300");
        let two = sent(vec![pod("a", json!({})), pod("b", json!({}))]);
        assert_eq!(
            (limit(&two[1]), limit(&two[3])),
            (json!("240"), json!("240"))
        );
        let named = pod("a", json!({ "healthy_within_seconds": 400 }));
        let two = sent(vec![named, pod("b", json!({}))]);
        assert_eq!(
            (limit(&two[1]), limit(&two[3])),
            (json!("400"), json!("80"))
        );
        let within = |r: &Value| r["healthy_within"].clone();
        assert_eq!((within(&two[0]), within(&two[2])), (json!(300), json!(80)));
        let other_name = sent(vec![pod("a", json!({ "healthy_within": 60 }))]);
        assert_eq!(limit(&other_name[1]), "60");
    }

    #[test]
    fn a_limit_out_of_range_or_an_address_off_the_host_is_refused() {
        assert!(problems(&[pod("a", json!({})), pod("b", json!({}))]).is_empty());
        for (more, needle) in [
            (json!({ "healthy_within_seconds": 481 }), "from 10 to 480"),
            (json!({ "healthy_within_seconds": "60" }), "from 10 to 480"),
            (
                json!({ "health_url": "http://10.0.0.1:8080/" }),
                "on the host itself",
            ),
            (
                json!({ "healthy_within_seconds": 60, "healthy_within": 60 }),
                "not both",
            ),
        ] {
            let all = problems(&[pod("a", more)]).join("\n");
            assert!(all.contains(needle), "{all}");
        }
        let long = json!({ "healthy_within_seconds": 300 });
        let all = problems(&[pod("a", long.clone()), pod("b", long)]).join("\n");
        assert!(all.contains("at most 480 seconds together"), "{all}");
        let file = json!({ "id": "f", "kind": "file", "health_url": "http://127.0.0.1:1/" });
        assert!(problems(&[file]).join("\n").contains("only a pod"));
    }
}
