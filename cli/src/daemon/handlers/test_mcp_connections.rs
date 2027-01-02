// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The `mcp_connections` and `mcp_registered_clients` tables, for tests
//! (Zaru ADR-0088 O6).

use std::collections::HashMap;
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use uuid::Uuid;

use aegis_orchestrator_core::infrastructure::repositories::postgres_mcp_connection::{
    ConnectionKind, McpConnectionRow,
};

use crate::daemon::handlers::mcp_connections::{ConnectionKeycloak, McpConnectionStore};

/// A Keycloak that holds these sessions, as (realm, person, client, session
/// id), and answers nothing else.
#[derive(Default)]
pub(crate) struct HeldSessions(pub(crate) Vec<[String; 4]>);

#[async_trait::async_trait]
impl ConnectionKeycloak for HeldSessions {
    async fn client_name(&self, _: &str, _: &str) -> Result<Option<String>, String> {
        Ok(None)
    }
    async fn delete_consent(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
        Err("not asked for here".into())
    }
    async fn delete_session(&self, _: &str, _: &str) -> Result<(), String> {
        Err("not asked for here".into())
    }
    async fn clients(&self, _: &str) -> Result<Vec<(String, String, Option<String>)>, String> {
        Err("not asked for here".into())
    }
    async fn has_sessions(&self, _: &str, _: &str) -> Result<bool, String> {
        Err("not asked for here".into())
    }
    async fn delete_client(&self, _: &str, _: &str) -> Result<(), String> {
        Err("not asked for here".into())
    }
    async fn user_active(&self, _: &str, _: &str) -> Result<bool, String> {
        Err("not asked for here".into())
    }
    async fn holds_session(
        &self,
        realm: &str,
        user_id: &str,
        client_id: &str,
        session_id: &str,
        _: DateTime<Utc>,
    ) -> Result<bool, String> {
        Ok(self
            .0
            .iter()
            .any(|held| *held == [realm, user_id, client_id, session_id]))
    }
}

#[derive(Default)]
pub(crate) struct Connections {
    pub(crate) rows: Mutex<Vec<McpConnectionRow>>,
    pub(crate) seen: Mutex<HashMap<(String, String), DateTime<Utc>>>,
    /// The connections cannot be read.
    pub(crate) unreadable: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl McpConnectionStore for Connections {
    async fn list_for_user(&self, user_id: &str) -> Result<Vec<McpConnectionRow>, String> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.user_id == user_id)
            .cloned()
            .collect())
    }
    async fn latest(
        &self,
        user_id: &str,
        client_id: &str,
    ) -> Result<Option<McpConnectionRow>, String> {
        if self.unreadable.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("the connections cannot be read".to_string());
        }
        Ok(self
            .rows
            .lock()
            .unwrap()
            .iter()
            .filter(|r| {
                r.kind == ConnectionKind::Mcp && r.user_id == user_id && r.client_id == client_id
            })
            .max_by_key(|r| r.created_at)
            .cloned())
    }
    async fn record(&self, row: &McpConnectionRow) -> Result<McpConnectionRow, String> {
        let mut rows = self.rows.lock().unwrap();
        if let Some(held) = rows.iter().find(|r| {
            r.kind == ConnectionKind::Mcp
                && r.user_id == row.user_id
                && r.client_id == row.client_id
                && r.revoked_at.is_none()
        }) {
            return Ok(held.clone());
        }
        rows.push(row.clone());
        Ok(row.clone())
    }
    async fn record_cli_session(&self, row: &McpConnectionRow) -> Result<McpConnectionRow, String> {
        let mut rows = self.rows.lock().unwrap();
        if let Some(held) = rows.iter_mut().find(|r| {
            r.kind == ConnectionKind::Cli
                && r.session_id == row.session_id
                && r.revoked_at.is_none()
        }) {
            held.note = row.note.clone();
            held.last_used_at = row.last_used_at;
            return Ok(held.clone());
        }
        rows.push(row.clone());
        Ok(row.clone())
    }
    async fn set_note(
        &self,
        id: Uuid,
        user_id: &str,
        note: &str,
    ) -> Result<Option<McpConnectionRow>, String> {
        let mut rows = self.rows.lock().unwrap();
        Ok(rows
            .iter_mut()
            .find(|r| r.id == id && r.user_id == user_id && r.revoked_at.is_none())
            .map(|r| {
                r.note = note.to_string();
                r.clone()
            }))
    }
    async fn mark_noticed(
        &self,
        id: Uuid,
        user_id: &str,
    ) -> Result<Option<McpConnectionRow>, String> {
        let mut rows = self.rows.lock().unwrap();
        Ok(rows
            .iter_mut()
            .find(|r| r.id == id && r.user_id == user_id && r.revoked_at.is_none())
            .map(|r| {
                r.noticed_at.get_or_insert_with(Utc::now);
                r.clone()
            }))
    }
    async fn cli_session_revoked(&self, session_id: &str) -> Result<bool, String> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .iter()
            .filter(|r| {
                r.kind == ConnectionKind::Cli && r.session_id.as_deref() == Some(session_id)
            })
            .max_by_key(|r| r.created_at)
            .is_some_and(|r| r.revoked_at.is_some()))
    }
    async fn touch(&self, id: Uuid) -> Result<(), String> {
        for r in self.rows.lock().unwrap().iter_mut().filter(|r| r.id == id) {
            r.last_used_at = Some(Utc::now());
        }
        Ok(())
    }
    async fn set_choice(
        &self,
        id: Uuid,
        user_id: &str,
        workspace: &str,
        profile_id: Option<Uuid>,
    ) -> Result<bool, String> {
        let mut rows = self.rows.lock().unwrap();
        match rows
            .iter_mut()
            .find(|r| r.id == id && r.user_id == user_id && r.revoked_at.is_none())
        {
            Some(r) => {
                r.workspace_tenant_id = Some(workspace.to_string());
                r.profile_id = profile_id;
                Ok(true)
            }
            None => Ok(false),
        }
    }
    async fn revoke(&self, id: Uuid, user_id: &str) -> Result<Option<McpConnectionRow>, String> {
        let mut rows = self.rows.lock().unwrap();
        match rows
            .iter_mut()
            .find(|r| r.id == id && r.user_id == user_id && r.revoked_at.is_none())
        {
            Some(r) => {
                r.revoked_at = Some(Utc::now());
                Ok(Some(r.clone()))
            }
            None => Ok(None),
        }
    }
    async fn client_in_use(&self, client_id: &str) -> Result<bool, String> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.client_id == client_id && r.revoked_at.is_none()))
    }
    async fn first_seen(&self, realm: &str, client_id: &str) -> Result<DateTime<Utc>, String> {
        Ok(*self
            .seen
            .lock()
            .unwrap()
            .entry((realm.to_string(), client_id.to_string()))
            .or_insert_with(Utc::now))
    }
    async fn forget_client(&self, realm: &str, client_id: &str) -> Result<(), String> {
        self.seen
            .lock()
            .unwrap()
            .remove(&(realm.to_string(), client_id.to_string()));
        Ok(())
    }
}
