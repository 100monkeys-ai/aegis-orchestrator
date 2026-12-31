// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # PushConfig Use Case (ADR-060)
//!
//! Controller pushes config update to a specific node.

use crate::application::cluster::refusal::refused;
use crate::domain::cluster::{ConfigLayerRepository, ConfigScope, ConfigType, NodeId};
use crate::domain::node_config::{
    check_node_layer_sets_no_contexts, check_stored_security_contexts,
};
use std::sync::Arc;

pub struct PushConfigUseCase {
    config_repo: Arc<dyn ConfigLayerRepository>,
}

impl PushConfigUseCase {
    pub fn new(config_repo: Arc<dyn ConfigLayerRepository>) -> Self {
        Self { config_repo }
    }

    pub async fn execute(
        &self,
        target_node_id: &NodeId,
        _config_version: &str,
        config_payload: &str,
    ) -> anyhow::Result<bool> {
        let payload: serde_json::Value = serde_json::from_str(config_payload)
            .map_err(|e| refused(format!("the configuration is not valid JSON: {e}")))?;
        // The node would refuse every call under a context it cannot read.
        check_stored_security_contexts(&payload).map_err(|e| refused(e.to_string()))?;
        check_node_layer_sets_no_contexts(&payload).map_err(|e| refused(e.to_string()))?;

        // Store as node-scoped override
        self.config_repo
            .upsert_layer(
                &ConfigScope::Node,
                &target_node_id.to_string(),
                &ConfigType::AegisConfig,
                payload,
            )
            .await?;

        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::cluster::{ConfigSnapshot, MergedConfig};
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Notes that a layer reached the store.
    #[derive(Default)]
    struct Store {
        reached: AtomicBool,
    }

    #[async_trait::async_trait]
    impl ConfigLayerRepository for Store {
        async fn get_layer(
            &self,
            _scope: &ConfigScope,
            _scope_key: &str,
            _config_type: &ConfigType,
        ) -> anyhow::Result<Option<ConfigSnapshot>> {
            Ok(None)
        }

        async fn upsert_layer(
            &self,
            _scope: &ConfigScope,
            _scope_key: &str,
            _config_type: &ConfigType,
            _payload: serde_json::Value,
        ) -> anyhow::Result<ConfigSnapshot> {
            self.reached.store(true, Ordering::SeqCst);
            anyhow::bail!("this store keeps nothing")
        }

        async fn get_merged_config(
            &self,
            _node_id: &NodeId,
            _tenant_id: Option<&str>,
            _config_type: &ConfigType,
        ) -> anyhow::Result<MergedConfig> {
            unimplemented!()
        }

        async fn list_layers(
            &self,
            _config_type: &ConfigType,
        ) -> anyhow::Result<Vec<ConfigSnapshot>> {
            Ok(vec![])
        }

        async fn delete_layer(
            &self,
            _scope: &ConfigScope,
            _scope_key: &str,
            _config_type: &ConfigType,
        ) -> anyhow::Result<bool> {
            Ok(false)
        }
    }

    /// Pushes `payload`; whether it reached the store, and the error.
    async fn push(payload: serde_json::Value) -> (bool, String) {
        let store = Arc::new(Store::default());
        let error = PushConfigUseCase::new(store.clone())
            .execute(&NodeId(uuid::Uuid::new_v4()), "v1", &payload.to_string())
            .await
            .expect_err("the store keeps nothing")
            .to_string();
        (store.reached.load(Ordering::SeqCst), error)
    }

    /// A layer with a security context that cannot be read is refused where
    /// it is written (zaru ITEM-2125).
    #[tokio::test]
    async fn a_layer_with_an_unreadable_security_context_is_not_stored() {
        let (stored, error) = push(serde_json::json!({
            "security_contexts": [{ "name": "npm-only", "denylist": ["cmd.run"] }]
        }))
        .await;
        assert!(!stored, "the layer was stored: {error}");
        assert!(error.contains("npm-only"), "{error}");
        assert!(error.contains("denylist"), "{error}");

        let (stored, _) = push(serde_json::json!({ "security_contexts": "none" })).await;
        assert!(!stored, "contexts that are no list were stored");
    }

    /// The node that pushed is told why its layer was refused, and nothing of
    /// a store that failed.
    #[tokio::test]
    async fn only_a_refusal_is_meant_for_the_node_that_pushed() {
        for (payload, is_refusal) in [
            ("{", true),
            (r#"{ "security_contexts": "none" }"#, true),
            (r#"{ "security_contexts": [] }"#, true),
            ("{}", false),
        ] {
            let error = PushConfigUseCase::new(Arc::new(Store::default()))
                .execute(&NodeId(uuid::Uuid::new_v4()), "v1", payload)
                .await
                .expect_err("the store keeps nothing");
            let refusal = error.downcast_ref::<crate::domain::for_people::ForPeople>();
            assert_eq!(refusal.is_some(), is_refusal, "{payload}: {error}");
        }
    }

    #[tokio::test]
    async fn a_layer_that_reads_is_stored() {
        let (stored, error) = push(serde_json::json!({ "deploy_builtins": true })).await;
        assert!(stored, "{error}");
    }

    /// The nodes of a database share one set of contexts, so a layer for one
    /// node sets none, not even an empty list.
    #[tokio::test]
    async fn a_layer_for_one_node_sets_no_security_contexts() {
        for contexts in [
            serde_json::json!([{ "name": "npm-only", "deny_list": ["cmd.run"] }]),
            serde_json::json!([]),
            serde_json::Value::Null,
        ] {
            let (stored, error) = push(serde_json::json!({ "security_contexts": contexts })).await;
            assert!(!stored, "{contexts} was stored");
            assert!(error.contains("global layer"), "{error}");
        }
    }
}
