// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! zaru ITEM-1864 (Q-79): the core a call starts in seals the edge command,
//! and whatever forwards it, a relay without the key included, passes it on
//! as it came.

use super::*;
use crate::domain::cluster::NodePeerStatus;
use crate::domain::edge::{EdgeCapabilities, EdgeConnectionState, EdgeDaemon};
use crate::domain::node_config::SealConfig;
use crate::infrastructure::edge::command_seal::{self, verify_command, CommandSealError};
use crate::infrastructure::seal::signature::SecurityTokenIssuer;
use std::sync::Mutex;

struct OneEdge(EdgeDaemon);

#[async_trait::async_trait]
impl EdgeDaemonRepository for OneEdge {
    async fn update_public_key(&self, _: &NodeId, _: &[u8]) -> anyhow::Result<()> {
        Ok(())
    }
    async fn upsert(&self, _: &EdgeDaemon) -> anyhow::Result<()> {
        Ok(())
    }
    async fn get(&self, id: &NodeId) -> anyhow::Result<Option<EdgeDaemon>> {
        Ok((*id == self.0.node_id).then(|| self.0.clone()))
    }
    async fn list_by_tenant(&self, _: &TenantId) -> anyhow::Result<Vec<EdgeDaemon>> {
        Ok(vec![self.0.clone()])
    }
    async fn list_all(&self) -> anyhow::Result<Vec<EdgeDaemon>> {
        Ok(vec![self.0.clone()])
    }
    async fn update_status(&self, _: &NodeId, _: NodePeerStatus) -> anyhow::Result<()> {
        Ok(())
    }
    async fn record_heartbeat(&self, _: &NodeId) -> anyhow::Result<()> {
        Ok(())
    }
    async fn update_tags(&self, _: &NodeId, _: &[String]) -> anyhow::Result<()> {
        Ok(())
    }
    async fn update_display_name(&self, _: &NodeId, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn update_capabilities(&self, _: &NodeId, _: &EdgeCapabilities) -> anyhow::Result<()> {
        Ok(())
    }
    async fn delete(&self, _: &NodeId) -> anyhow::Result<()> {
        Ok(())
    }
}

/// Keeps what core forwards.
#[derive(Default)]
struct Forwarded(Mutex<Vec<DispatchRequest>>);

#[async_trait::async_trait]
impl RemoteEdgeInvoker for Forwarded {
    async fn invoke(
        &self,
        req: &DispatchRequest,
        _from_peer: bool,
    ) -> Result<EdgeResult, EdgeRouterError> {
        self.0.lock().unwrap().push(req.clone());
        Ok(EdgeResult::default())
    }
}

fn node() -> NodeId {
    NodeId(Uuid::from_u128(7))
}

fn tenant() -> TenantId {
    TenantId::from_string("t-1").unwrap()
}

fn dispatcher(registry: EdgeConnectionRegistry) -> DispatchToEdgeService {
    let edge = EdgeDaemon {
        node_id: node(),
        tenant_id: tenant(),
        public_key: vec![],
        capabilities: EdgeCapabilities::default(),
        status: NodePeerStatus::Active,
        connection: EdgeConnectionState::Disconnected {
            since: chrono::Utc::now(),
        },
        last_heartbeat_at: None,
        enrolled_at: chrono::Utc::now(),
        display_name: "edge-1".into(),
    };
    DispatchToEdgeService::new(Arc::new(OneEdge(edge)), registry)
}

fn signer() -> Arc<EdgeCommandSigner> {
    let pem = command_seal::tests::pem();
    let issuer = SecurityTokenIssuer::new(&pem, "https://c.example", &SealConfig::default());
    Arc::new(EdgeCommandSigner::new(Arc::new(issuer.unwrap())))
}

/// A call as a user makes it; `signature` is whatever the caller sent.
fn call(signature: &[u8]) -> DispatchRequest {
    let text = |s: &str| prost_types::Value {
        kind: Some(prost_types::value::Kind::StringValue(s.into())),
    };
    DispatchRequest {
        node_id: node(),
        tenant_id: tenant(),
        tool_name: "host.facts".into(),
        args: Struct {
            fields: [("b".into(), text("2")), ("a".into(), text("1"))].into(),
        },
        security_context_name: "host-admin".into(),
        user_seal_envelope: SealEnvelope {
            user_security_token: "h.p.s".into(),
            tenant_id: "t-1".into(),
            security_context_name: "host-admin".into(),
            payload: None,
            signature: signature.to_vec(),
        },
        deadline: Duration::from_secs(5),
    }
}

/// What core hands to the relay for `req`.
async fn forwarded_by_core(req: DispatchRequest) -> DispatchRequest {
    let core = dispatcher(EdgeConnectionRegistry::new());
    core.set_command_signer(signer());
    let relay = Arc::new(Forwarded::default());
    core.set_remote(relay.clone());
    core.dispatch(req).await.unwrap();
    let mut sent = relay.0.lock().unwrap();
    assert_eq!(sent.len(), 1);
    sent.remove(0)
}

/// What the edge receives when `holder`, which holds its stream, is asked
/// to run the forwarded `req`.
async fn at_the_edge(
    signer: Option<Arc<EdgeCommandSigner>>,
    req: DispatchRequest,
) -> InvokeToolCommand {
    let registry = EdgeConnectionRegistry::new();
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let stream = registry.register(node(), tx);
    let holder = Arc::new(dispatcher(registry));
    if let Some(signer) = signer {
        holder.set_command_signer(signer);
    }
    let running = tokio::spawn(async move { holder.dispatch_forwarded(req).await });
    let Some(OutCmd::InvokeTool(command)) = rx.recv().await.unwrap().command else {
        panic!("the edge was sent something else");
    };
    drop(stream);
    assert!(running.await.unwrap().is_err());
    command
}

#[tokio::test]
async fn a_relay_without_the_key_delivers_a_command_core_sealed() {
    let forwarded = forwarded_by_core(call(b"")).await;
    let command = at_the_edge(None, forwarded).await;
    let pinned = signer().pinned_keys_document();
    let claims = verify_command(Some(&pinned), &node().to_string(), &command).unwrap();
    assert_eq!(claims.jti, command.command_id);
    assert_eq!(claims.tool, "host.facts");
}

#[tokio::test]
async fn each_forwarded_command_has_its_own_id() {
    let one = at_the_edge(None, forwarded_by_core(call(b"")).await).await;
    let two = at_the_edge(None, forwarded_by_core(call(b"")).await).await;
    assert_ne!(one.command_id, two.command_id);
}

#[tokio::test]
async fn core_seals_over_whatever_signature_the_caller_sent() {
    let stolen = forwarded_by_core(call(b"")).await.user_seal_envelope;
    let again = forwarded_by_core(call(&stolen.signature))
        .await
        .user_seal_envelope;
    assert_ne!(again.signature, stolen.signature);
}

#[tokio::test]
async fn a_forwarded_command_without_a_seal_is_never_sealed_on_the_way() {
    let pinned = signer().pinned_keys_document();
    for holder in [None, Some(signer())] {
        let command = at_the_edge(holder, call(b"")).await;
        assert_eq!(
            verify_command(Some(&pinned), &node().to_string(), &command),
            Err(CommandSealError::Unsealed)
        );
    }
}
