// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The versions of a node's configuration and their states (ADR-061, DEC-61
//! clauses 2 and 3), and `SyncConfig` over them, with the store in memory.

use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{json, Value};

use aegis_orchestrator_core::application::cluster::{SyncConfigResult, SyncConfigUseCase};
use aegis_orchestrator_core::domain::node_config_versions::{
    merge_layer, AssignmentState, ConfigVersion, NodeConfigSnapshot, NodeConfigStanding,
    NodeConfigVersions,
};
use aegis_orchestrator_core::domain::shared_kernel::NodeId;

fn version(number: i64) -> ConfigVersion {
    ConfigVersion::new(number).expect("a version is 1 or more")
}

fn standing(newest: i64, distributed: bool, acknowledged: Option<i64>) -> NodeConfigStanding {
    NodeConfigStanding {
        assigned: NodeConfigSnapshot {
            version: version(newest),
            aegis_config: json!({}),
            runtime_registry: json!({}),
            assigned_at: chrono::Utc::now(),
        },
        distributed,
        acknowledged: acknowledged.map(version),
    }
}

#[test]
fn the_state_follows_from_what_was_sent_and_what_the_node_confirmed() {
    for (newest, distributed, acknowledged, state, pending) in [
        (1, false, None, AssignmentState::Assigned, Some(1)),
        (1, true, None, AssignmentState::Distributed, Some(1)),
        (1, true, Some(1), AssignmentState::Acknowledged, None),
        (1, false, Some(1), AssignmentState::Acknowledged, None),
        (2, false, Some(1), AssignmentState::Stale, Some(2)),
        (2, true, Some(1), AssignmentState::Distributed, Some(2)),
    ] {
        let held = standing(newest, distributed, acknowledged);
        assert_eq!(held.state(), state, "{held:?}");
        assert_eq!(held.pending(), pending.map(version), "{held:?}");
    }
    for (state, name) in [
        (AssignmentState::Assigned, "assigned"),
        (AssignmentState::Distributed, "distributed"),
        (AssignmentState::Acknowledged, "acknowledged"),
        (AssignmentState::Stale, "stale"),
    ] {
        assert_eq!(json!(state), name);
    }
}

/// A content hash, as the registry once held, is no version.
#[test]
fn a_version_is_a_number_that_grows() {
    assert_eq!(ConfigVersion::parse("12"), Some(version(12)));
    for no_version in [
        "",
        "0",
        "-1",
        "v1",
        "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a",
    ] {
        assert_eq!(ConfigVersion::parse(no_version), None, "{no_version}");
    }
    assert_eq!(ConfigVersion::FIRST, version(1));
    assert!(version(9).next() > version(9));
    assert_eq!(version(9).next().to_string(), "10");
}

#[test]
fn a_later_layer_wins_field_by_field() {
    let mut merged = json!({ "a": { "x": 1, "y": 1 }, "b": [1, 2] });
    merge_layer(&mut merged, &json!({ "a": { "y": 2 }, "b": [3] }));
    assert_eq!(merged, json!({ "a": { "x": 1, "y": 2 }, "b": [3] }));
}

/// One node's versions, numbered as its content changes.
struct OneNode {
    node_id: NodeId,
    held: Mutex<NodeConfigStanding>,
}

impl OneNode {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            node_id: NodeId::new(),
            held: Mutex::new(standing(1, false, None)),
        })
    }

    fn change(&self, aegis_config: Value, runtime_registry: Value) {
        let mut held = self.held.lock();
        held.assigned.version = held.assigned.version.next();
        held.assigned.aegis_config = aegis_config;
        held.assigned.runtime_registry = runtime_registry;
        held.distributed = false;
    }

    fn state(&self) -> AssignmentState {
        self.held.lock().state()
    }
}

#[async_trait::async_trait]
impl NodeConfigVersions for OneNode {
    async fn standing(&self, node_id: &NodeId) -> anyhow::Result<Option<NodeConfigStanding>> {
        Ok((*node_id == self.node_id).then(|| self.held.lock().clone()))
    }
    async fn record_distributed(&self, _: &NodeId, sent: ConfigVersion) -> anyhow::Result<()> {
        let mut held = self.held.lock();
        if held.assigned.version == sent {
            held.distributed = true;
        }
        Ok(())
    }
    async fn acknowledge(&self, _: &NodeId, running: ConfigVersion) -> anyhow::Result<bool> {
        let mut held = self.held.lock();
        let known = held.assigned.version == running || held.acknowledged == Some(running);
        if known {
            held.acknowledged = Some(running);
        }
        Ok(known)
    }
}

/// DEC-61 clause 3: a node that is behind gets the current snapshot, both
/// kinds of it, and is acknowledged only once it says that it runs it.
#[tokio::test]
async fn a_node_that_is_behind_is_sent_the_current_snapshot() {
    let node = OneNode::new();
    let sync = SyncConfigUseCase::new(node.clone());
    assert_eq!(node.state(), AssignmentState::Assigned);

    let SyncConfigResult::Updated { latest_version, .. } =
        sync.execute(&node.node_id, "").await.unwrap()
    else {
        panic!("a node that runs no version is behind");
    };
    assert_eq!(latest_version, "1");
    assert_eq!(node.state(), AssignmentState::Distributed, "only sent");

    let confirmed = sync.execute(&node.node_id, "1").await.unwrap();
    assert!(matches!(confirmed, SyncConfigResult::UpToDate));
    assert_eq!(node.state(), AssignmentState::Acknowledged);

    node.change(json!({ "deploy_builtins": true }), json!({ "runtime": {} }));
    assert_eq!(node.state(), AssignmentState::Stale);
    let SyncConfigResult::Updated {
        latest_version,
        config_delta,
    } = sync.execute(&node.node_id, "1").await.unwrap()
    else {
        panic!("a node on version 1 is behind version 2");
    };
    assert_eq!(latest_version, "2");
    assert_eq!(
        serde_json::from_str::<Value>(&config_delta).unwrap(),
        json!({
            "aegis-config": { "deploy_builtins": true },
            "runtime-registry": { "runtime": {} },
        })
    );
}

/// A version the registry never gave the node is no confirmation.
#[tokio::test]
async fn a_version_the_node_was_never_given_confirms_nothing() {
    let node = OneNode::new();
    let sync = SyncConfigUseCase::new(node.clone());
    for claimed in ["7", "abc"] {
        let answer = sync.execute(&node.node_id, claimed).await.unwrap();
        assert!(
            matches!(answer, SyncConfigResult::Updated { .. }),
            "{claimed}"
        );
        assert_eq!(node.held.lock().acknowledged, None, "{claimed}");
    }
    let stranger = sync.execute(&NodeId::new(), "1").await.unwrap();
    assert!(matches!(stranger, SyncConfigResult::NotRegistered));
}
