// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `host.facts`' groups (zaru ITEM-1978's question among them): what a call
//! may ask, what is left behind, and how each group is read.

use std::collections::BTreeSet;

use serde_json::{json, Value};

use super::edge_facts::{
    accounts_from, bounded, containers_from, disks_from, expiry_from, listed, listening_from,
    load_from, memory_from, pod_processes, podman_argv, read, units_from, uptime_from, Account,
    Asked, GROUPS,
};

#[test]
fn a_call_can_carry_groups_and_unit_names_and_nothing_else() {
    assert_eq!(Asked::from_args(&json!({})), Ok(None));
    assert_eq!(Asked::from_args(&Value::Null), Ok(None));
    let asked = Asked::from_args(
        &json!({ "groups": ["memory", "units", "memory"], "units": ["aegis-edge.service"] }),
    )
    .unwrap()
    .unwrap();
    assert_eq!(asked.groups, ["memory", "units"]);
    assert_eq!(asked.units, ["aegis-edge.service"]);

    for unit in ["backup.path", "swapfile.swap", "session-1.scope"] {
        let asked = json!({ "groups": ["units"], "units": [unit] });
        assert!(Asked::from_args(&asked).is_ok(), "{unit}");
    }

    for refused in [
        json!({ "groups": ["environment"] }),
        json!({ "groups": ["memory"], "command": ["id"] }),
        json!({ "groups": ["disks"], "path": "/etc/shadow" }),
        json!({ "groups": "memory" }),
        json!({ "groups": ["memory"], "units": ["ssh.service"] }),
        json!({ "groups": ["units"], "units": ["--property=Environment"] }),
        json!({ "groups": ["units"], "units": ["ssh.service; id"] }),
        json!({ "groups": ["units"], "units": ["/etc/passwd"] }),
        json!({ "groups": ["units"], "units": vec!["a.service"; 21] }),
    ] {
        assert!(Asked::from_args(&refused).is_err(), "{refused}");
    }
    let why = Asked::from_args(&json!({ "groups": ["environment"] })).unwrap_err();
    assert!(GROUPS.iter().all(|g| why.contains(g)), "{why}");
}

#[tokio::test]
async fn the_basics_answer_alone_and_a_group_answers_beside_them() {
    let basics = read(&json!({})).await.unwrap();
    assert!(basics.get("groups").is_none(), "{basics}");
    let more = read(&json!({ "groups": ["memory", "daemon"] }))
        .await
        .unwrap();
    assert_eq!(more["hostname"], basics["hostname"]);
    assert_eq!(
        more["groups"]["daemon"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    assert!(
        more["groups"]["memory"]["total"].as_u64() > Some(0),
        "{more}"
    );
    assert_eq!(more["groups"].as_object().unwrap().len(), 2, "{more}");
}

#[test]
fn a_container_answers_no_command_label_mount_or_environment() {
    let ps = json!([{
        "Names": ["aegis-core-aegis-runtime"],
        "PodName": "aegis-core",
        "Image": "ghcr.io/100monkeys-ai/aegis-runtime:main",
        "ImageID": "0a1b",
        "State": "running",
        "Status": "Up 3 hours (healthy)",
        "StartedAt": 1_766_500_000,
        "Pid": 4242,
        "Command": ["serve", "--key", "marker-command"],
        "Labels": { "note": "marker-label" },
        "Mounts": ["/srv/marker-mount"],
        "Env": ["TOKEN=marker-environment"],
    }, {
        "Names": ["alone"], "PodName": "", "Image": "busybox", "ImageID": "ffff",
        "State": "exited", "Status": "Exited (0) 2 days ago", "StartedAt": 0, "Pid": 0,
    }]);
    let images = json!([{ "Id": "0a1b", "Digest": "sha256:77", "Names": ["x"] }]);
    let rows = containers_from(&ps, &images, "aegis");
    assert_eq!(
        rows[0],
        json!({
            "user": "aegis",
            "pod": "aegis-core",
            "name": "aegis-core-aegis-runtime",
            "image": "ghcr.io/100monkeys-ai/aegis-runtime:main",
            "digest": "sha256:77",
            "state": "running",
            "health": "healthy",
            "started_at": "2025-12-23T14:26:40+00:00",
        })
    );
    assert_eq!(rows[1]["pod"], Value::Null);
    assert_eq!(rows[1]["started_at"], Value::Null);
    assert!(!json!(rows).to_string().contains("marker"), "{rows:?}");
    // Only a running pod has a network to ask.
    assert_eq!(
        pod_processes(&ps).into_iter().collect::<Vec<_>>(),
        [("aegis-core".to_string(), 4242)]
    );
}

#[test]
fn only_root_and_users_systemd_keeps_running_are_asked_for_containers() {
    let passwd = "root:x:0:0:root:/root:/bin/bash\naegis:x:1001:1001::/home/aegis:/bin/bash\n\
                  someone:x:1002:1002::/home/someone:/bin/bash\n";
    let names: Vec<String> = accounts_from(passwd, &BTreeSet::from(["aegis".to_string()]))
        .into_iter()
        .map(|a| format!("{} {} {}", a.name, a.uid, a.home))
        .collect();
    assert_eq!(names, ["root 0 /root", "aegis 1001 /home/aegis"]);
}

/// Podman ends by itself: `runuser` is what a time limit here would kill, and
/// what it started would go on.
#[test]
fn podman_runs_as_its_user_and_ends_by_itself() {
    let account = |name: &str, uid| Account {
        name: name.into(),
        uid,
        home: format!("/home/{name}"),
    };
    assert_eq!(
        podman_argv(&account("aegis", 1001), &["ps", "--all"]).join(" "),
        "runuser -u aegis -- env HOME=/home/aegis XDG_RUNTIME_DIR=/run/user/1001 \
         timeout --kill-after=1 8 podman ps --all"
    );
    let root = podman_argv(&account("root", 0), &["ps"]).join(" ");
    assert!(!root.contains("XDG_RUNTIME_DIR"), "{root}");
}

#[test]
fn each_group_is_read_from_the_hosts_own_words() {
    let memory = memory_from(
        "MemTotal:       65536 kB\nMemFree:         1024 kB\nMemAvailable:   32768 kB\n\
         SwapTotal:       2048 kB\nSwapFree:        2048 kB\n",
    )
    .unwrap();
    assert_eq!(memory["total"], 65536 * 1024);
    assert_eq!(memory["available"], 32768 * 1024);
    assert_eq!(memory["swap_free"], 2048 * 1024);

    assert_eq!(
        load_from("0.42 1.50 2.00 3/900 12345\n").unwrap()["5m"],
        1.5
    );

    let now = "2026-12-23T18:00:00Z".parse().unwrap();
    let up = uptime_from("3600.55 7000.10\n", now).unwrap();
    assert_eq!(up["booted_at"], "2026-12-23T17:00:00+00:00");

    let disks = disks_from(
        "Type 1B-blocks Used Avail Inodes IUsed IFree Mounted on\n\
         ext4 1000 400 600 50 10 40 /mnt/a disk\nvfat 10 1 9 - - - /boot/efi\n",
    );
    assert_eq!(disks[0]["mount"], "/mnt/a disk");
    assert_eq!(disks[0]["available"], 600);
    assert_eq!(disks[1]["inodes"], Value::Null);

    let units = units_from(
        "Id=aegis-edge.service\nLoadState=loaded\nActiveState=failed\nSubState=failed\n\
         Result=exit-code\nNRestarts=4\nActiveEnterTimestamp=\n\n\
         Id=ssh.service\nLoadState=loaded\n",
    );
    assert_eq!(units.len(), 2);
    assert_eq!(units[0]["result"], "exit-code");
    assert_eq!(units[0]["active_since"], Value::Null);

    assert_eq!(
        expiry_from("notAfter=Mar  3 09:15:00 2027 GMT\n").as_deref(),
        Some("2027-03-03T09:15:00+00:00")
    );
}

#[test]
fn a_listening_port_is_read_and_a_connection_is_not() {
    let word = |bytes: [u8; 4]| format!("{:08X}", u32::from_ne_bytes(bytes));
    let loopback = word([127, 0, 0, 1]);
    let table = format!(
        "  sl  local_address rem_address   st\n\
         0: {loopback}:1F90 00000000:0000 0A 0 0\n\
         1: {loopback}:A000 {loopback}:1F90 01 0 0\n"
    );
    assert_eq!(
        listening_from(&table, "tcp"),
        [("127.0.0.1".to_string(), 8080)]
    );
    let zero = "0".repeat(32);
    let any = format!("  sl\n 0: {zero}:0035 {zero}:0000 0A\n");
    assert_eq!(listening_from(&any, "tcp6"), [("::".to_string(), 53)]);
}

#[test]
fn an_answer_is_bounded_and_says_what_it_leaves_out() {
    let many = listed((0..250).map(|i| json!(i)).collect());
    assert_eq!(many["rows"].as_array().unwrap().len(), 150);
    assert_eq!(many["left_out"], 100);
    let long = bounded(Ok(json!({ "name": "x".repeat(1000) })));
    assert_eq!(long["name"].as_str().unwrap().len(), 259);
    let huge = bounded(Ok(json!(vec!["y".repeat(200); 400])));
    assert_eq!(huge, json!({ "error": "the answer is too large" }));
    // A list that is too large still answers what fits.
    let row = json!({ "name": "n".repeat(250), "image": "i".repeat(250) });
    let mut wide = listed(vec![row; 160]);
    wide["unread"] = json!(["podman did not answer for root"]);
    let fits = bounded(Ok(wide));
    let shown = fits["rows"].as_array().unwrap().len();
    assert!(shown > 50, "{shown} rows");
    assert_eq!(fits["left_out"], 160 - shown);
    assert_eq!(fits["unread"][0], "podman did not answer for root");
    assert!(fits.to_string().len() <= 64 * 1024);
    assert_eq!(bounded(Err("no".into())), json!({ "error": "no" }));
}
