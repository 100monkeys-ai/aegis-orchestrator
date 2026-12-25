// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! How many members of a hub ring are away is a metric, so that an alert can
//! say so: the ring heals round a lost member, and nothing else shows it.

use std::collections::HashSet;

use chrono::{Duration, Utc};
use metrics_exporter_prometheus::PrometheusBuilder;

use super::{report_members_away, RING_MEMBERS_AWAY_METRIC};
use crate::domain::edge_ring::{heal_step, HubRingDeclaration};
use crate::domain::shared_kernel::{NodeId, TenantId};

#[test]
fn a_member_counts_as_away_once_the_grace_has_passed_and_until_it_is_back() {
    let tenant = TenantId::new("t-465fa94f-36a6-464b-b82d-88f2bc07b03e").unwrap();
    let members: Vec<NodeId> = (0..4).map(|_| NodeId::new()).collect();
    let ring = HubRingDeclaration {
        name: "platform".into(),
        members: members.iter().map(NodeId::to_string).collect(),
        ..Default::default()
    }
    .validate(&tenant, "user-1")
    .unwrap();
    let start = Utc::now();
    let mut health = ring.initial_health(start);
    let all: HashSet<NodeId> = members.iter().copied().collect();
    let two: HashSet<NodeId> = members[2..].iter().copied().collect();
    let grace = Duration::seconds(i64::from(ring.grace_seconds));
    let hold = Duration::seconds(i64::from(ring.hold_seconds));

    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let mut away_after = |live: &HashSet<NodeId>, at| {
        heal_step(&ring, &mut health, live, at);
        metrics::with_local_recorder(&recorder, || report_members_away(&ring, &health));
        let scrape = handle.render();
        let line = scrape
            .lines()
            .find(|l| l.starts_with(RING_MEMBERS_AWAY_METRIC))
            .unwrap_or_else(|| panic!("no such metric: {scrape}"))
            .to_string();
        assert!(line.contains("ring=\"platform\""), "{line}");
        assert!(
            line.contains("tenant=\"t-465fa94f-36a6-464b-b82d-88f2bc07b03e\""),
            "{line}"
        );
        line.rsplit(' ').next().unwrap_or_default().to_string()
    };

    assert_eq!(away_after(&all, start), "0");
    assert_eq!(away_after(&two, start), "0", "within the grace");
    let lost = start + grace;
    assert_eq!(away_after(&two, lost), "2", "past the grace");
    assert_eq!(away_after(&all, lost), "2", "back, within the hold");
    assert_eq!(away_after(&all, lost + hold), "0", "back past the hold");
}
