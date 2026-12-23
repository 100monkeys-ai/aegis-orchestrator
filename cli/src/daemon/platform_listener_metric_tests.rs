// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Whether the platform listener serves is a metric (zaru ITEM-1866): core
//! answers `/health` without it, so for a day only one log line said that the
//! temporal worker had no certificate.

use super::{open_platform_ca, report_platform_listener, PLATFORM_LISTENER_METRIC};
use aegis_orchestrator_core::domain::node_config::NodeConfigManifest;
use metrics_exporter_prometheus::PrometheusBuilder;

#[tokio::test]
async fn a_core_whose_platform_ca_does_not_open_reports_its_listener_down() {
    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let _recorder = metrics::set_default_local_recorder(&recorder);

    let mut config = NodeConfigManifest::default();
    config.spec.platform = None;
    assert!(open_platform_ca(&config, None).await.is_none());

    let scrape = handle.render();
    assert!(
        scrape.contains(&format!("{PLATFORM_LISTENER_METRIC} 0")),
        "{scrape}"
    );
}

#[test]
fn a_serving_platform_listener_reports_1() {
    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    metrics::with_local_recorder(&recorder, || report_platform_listener(true));
    let scrape = handle.render();
    assert!(
        scrape.contains(&format!("{PLATFORM_LISTENER_METRIC} 1")),
        "{scrape}"
    );
}
