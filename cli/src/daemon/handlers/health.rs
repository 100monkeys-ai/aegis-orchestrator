// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Health check handlers.

use std::sync::Arc;

use axum::extract::State;
use axum::Json;

use crate::daemon::state::AppState;

#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct HealthView {
    pub(crate) status: String,
    pub(crate) mode: String,
    pub(crate) uptime_seconds: u64,
    /// The commit CI built the running executable from; `null` for a local
    /// build.
    pub(crate) commit: Option<&'static str>,
}

pub(crate) async fn health_handler(State(state): State<Arc<AppState>>) -> Json<HealthView> {
    Json(health_view(state.start_time.elapsed().as_secs()))
}

fn health_view(uptime_seconds: u64) -> HealthView {
    HealthView {
        status: "healthy".to_string(),
        mode: "live".to_string(),
        uptime_seconds,
        commit: crate::daemon::handlers::daemon_release::BUILD_COMMIT,
    }
}

pub(crate) async fn readiness_handler(
    State(state): State<Arc<AppState>>,
) -> Json<serde_json::Value> {
    let temporal_ready = if state.config.spec.temporal.is_some() {
        state.temporal_client_container.read().await.is_some()
    } else {
        true
    };

    let database_ready = state.config.spec.database.is_none() || state.cluster_repo.is_some();

    Json(serde_json::json!({
        "status": if temporal_ready && database_ready { "ready" } else { "degraded" },
        "uptime_seconds": state.start_time.elapsed().as_secs(),
        "dependencies": {
            "database": database_ready,
            "temporal": temporal_ready,
            "cluster_repository": state.cluster_repo.is_some(),
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::health_view;
    use crate::daemon::handlers::daemon_release::BUILD_COMMIT;

    /// A member's commit is read from its `/health`: the commit CI built the
    /// running executable from, `null` for a local build.
    #[test]
    fn health_names_the_commit_the_node_runs() {
        let view = serde_json::to_value(health_view(7)).expect("health view");
        assert!(
            view.as_object().is_some_and(|o| o.contains_key("commit")),
            "/health does not name the commit: {view}"
        );
        assert_eq!(view["commit"], serde_json::json!(BUILD_COMMIT));
        assert_eq!(view["uptime_seconds"], 7);
    }
}
