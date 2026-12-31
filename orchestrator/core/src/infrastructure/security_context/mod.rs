// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0

use anyhow::Result;
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

use crate::domain::node_config::ClosedContext;
use crate::domain::security_context::repository::SecurityContextRepository;
use crate::domain::security_context::SecurityContext;

pub struct InMemorySecurityContextRepository {
    contexts: Arc<RwLock<HashMap<String, SecurityContext>>>,
    closed: Arc<RwLock<HashMap<String, ClosedContext>>>,
}

impl InMemorySecurityContextRepository {
    pub fn new() -> Self {
        Self {
            contexts: Arc::new(RwLock::new(HashMap::new())),
            closed: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Close a context this node could not read: a lookup of its name is
    /// refused with the [`ClosedContext`] itself, never answered as unknown.
    pub async fn close(&self, context: ClosedContext) {
        let mut guard = self.closed.write().await;
        guard.insert(context.name.clone(), context);
    }
}

impl Default for InMemorySecurityContextRepository {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl SecurityContextRepository for InMemorySecurityContextRepository {
    async fn find_by_name(&self, name: &str) -> Result<Option<SecurityContext>> {
        if let Some(closed) = self.closed.read().await.get(name) {
            return Err(closed.clone().into());
        }
        let guard = self.contexts.read().await;
        Ok(guard.get(name).cloned())
    }

    async fn save(&self, context: SecurityContext) -> Result<()> {
        let mut guard = self.contexts.write().await;
        guard.insert(context.name.clone(), context);
        Ok(())
    }

    async fn list_all(&self) -> Result<Vec<SecurityContext>> {
        let guard = self.contexts.read().await;
        Ok(guard.values().cloned().collect())
    }

    async fn delete(&self, name: &str) -> Result<bool> {
        let mut guard = self.contexts.write().await;
        Ok(guard.remove(name).is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_closed_context_is_refused_with_its_reason() {
        let contexts = InMemorySecurityContextRepository::new();
        let closed = ClosedContext {
            name: "npm-only".to_string(),
            reason: "the layer cannot be read".to_string(),
        };
        contexts.close(closed.clone()).await;
        let refused = contexts
            .find_by_name("npm-only")
            .await
            .expect_err("a closed context");
        assert_eq!(refused.downcast_ref::<ClosedContext>(), Some(&closed));
        assert!(contexts.find_by_name("another").await.unwrap().is_none());
    }
}
