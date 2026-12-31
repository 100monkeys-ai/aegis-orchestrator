// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! zaru ITEM-1864 (Q-79): the core a call starts in seals the edge command,
//! and whatever forwards it, a relay without the key included, passes it on
//! as it came.

use super::*;
use crate::domain::cluster::NodePeerStatus;
use crate::domain::edge::{EdgeCapabilities, EdgeConnectionState, EdgeDaemon, Enrolment};
use crate::domain::edge_secrets::{EdgeSecretLog, NotRecorded, SentSecret};
use crate::domain::node_config::{SealConfig, SealVaultKey};
use crate::infrastructure::edge::command_seal::{self, verify_command, CommandSealError};
use crate::infrastructure::seal::signature::SecurityTokenIssuer;
use crate::infrastructure::seal::signing_key::tests::{opened, StandIn, Vault};
use crate::infrastructure::seal::signing_key::VAULT_ANSWER_LIMIT;
use std::collections::BTreeSet;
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
        capabilities: EdgeCapabilities {
            local_tools: vec![
                EdgeSupport::CommandEnv.declared_as().into(),
                "ssh.host.run".into(),
            ],
            ..EdgeCapabilities::default()
        },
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
        stop_if_abandoned: false,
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

/// The host, the run and the names of the secrets sent for it.
type Kept = (NodeId, Option<String>, Vec<String>);

/// Keeps what it is told, unless it is `full`.
#[derive(Default)]
struct SecretLog {
    kept: Mutex<Vec<Kept>>,
    full: bool,
}

#[async_trait::async_trait]
impl EdgeSecretLog for SecretLog {
    async fn sending(
        &self,
        edge: &Enrolment,
        run: Option<&str>,
        secrets: &BTreeSet<String>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(!self.full, "no room");
        let names = secrets.iter().cloned().collect();
        let mut kept = self.kept.lock().unwrap();
        kept.push((edge.node_id, run.map(str::to_string), names));
        Ok(())
    }
    async fn sent(&self, _: &TenantId, _: &NodeId) -> anyhow::Result<Vec<SentSecret>> {
        Ok(vec![])
    }
}

/// A `cmd.run` of the run `run-1`, with two secrets of its workspace.
fn step_with_secrets() -> DispatchRequest {
    use crate::application::host_state_service::{principal_envelope, HostStatePrincipal};

    let by = HostStatePrincipal::Attested {
        principal: "user-1".into(),
        via: "workflow_run",
        reference: "run-1".into(),
    };
    let args = serde_json::json!({
        "command": "make",
        "env_additions": {
            "TOKEN": "((secret.registry/push#token))",
            "KEY": "((secret.deploy/key#pem))",
        },
        "secrets": { "registry/push#token": "canary-1", "deploy/key#pem": "canary-2" },
    });
    DispatchRequest {
        tool_name: "cmd.run".into(),
        args: crate::application::edge::json_value_to_prost_struct(args).unwrap(),
        user_seal_envelope: principal_envelope(&by, &tenant(), "host-admin".into()),
        ..call(b"")
    }
}

/// zaru ITEM-907: the member a step starts in records which secrets its host
/// is given, for which run, and never a value. Whoever forwards the command
/// does not record it again, and a step without a secret records nothing.
#[tokio::test]
async fn the_secrets_a_host_is_given_are_recorded_once_by_name() {
    let mut commands = vec![step_with_secrets()];
    for (forwarded, records) in [(false, 1), (true, 0)] {
        let member = dispatcher(EdgeConnectionRegistry::new());
        let log = Arc::new(SecretLog::default());
        let next = Arc::new(Forwarded::default());
        member.set_command_signer(signer());
        member.set_secret_log(log.clone());
        member.set_remote(next.clone());
        let command = commands.pop().unwrap();
        if forwarded {
            member.dispatch_forwarded(command).await.unwrap();
        } else {
            member.dispatch(command).await.unwrap();
            member.dispatch(call(b"")).await.unwrap();
        }
        commands.push(next.0.lock().unwrap().remove(0));

        let kept = log.kept.lock().unwrap();
        assert_eq!(kept.len(), records);
        for record in kept.iter() {
            let names = ["deploy/key#pem", "registry/push#token"].map(String::from);
            assert_eq!(*record, (node(), Some("run-1".into()), names.to_vec()));
        }
    }
}

/// zaru ITEM-907: a host is given no secret that is not on record.
#[tokio::test]
async fn a_step_whose_secrets_cannot_be_recorded_is_not_sent() {
    let full = Arc::new(SecretLog {
        full: true,
        ..SecretLog::default()
    });
    for log in [Some(full), None] {
        let core = dispatcher(EdgeConnectionRegistry::new());
        let relay = Arc::new(Forwarded::default());
        core.set_command_signer(signer());
        core.set_remote(relay.clone());
        if let Some(log) = log {
            core.set_secret_log(log);
        }
        assert_eq!(
            core.dispatch(step_with_secrets()).await,
            Err(EdgeRouterError::SecretsNotRecorded(NotRecorded(node())))
        );
        assert!(relay.0.lock().unwrap().is_empty());
        core.dispatch(call(b"")).await.unwrap();
    }
}

/// The command of [`step_with_secrets`] for the host of the edge `daemon`,
/// through its hub.
fn step_through_a_hub(daemon: NodeId) -> DispatchRequest {
    let step = step_with_secrets();
    let args = serde_json::json!({
        "tool": "cmd.run",
        "args": crate::application::edge::prost_struct_to_json(&step.args),
        "spoke": { "name": "member-1", "daemon": daemon.to_string() },
    });
    DispatchRequest {
        tool_name: "ssh.host.run".into(),
        args: crate::application::edge::json_value_to_prost_struct(args).unwrap(),
        ..step
    }
}

/// ADR-157 clause 29: the secrets of a command that goes through a hub are
/// recorded for the hub and for the host, and it is not sent when the host's
/// record cannot be made.
#[tokio::test]
async fn the_secrets_of_a_command_through_a_hub_are_recorded_for_both() {
    let stranger = NodeId(Uuid::from_u128(8));
    for (host, sent) in [(node(), true), (stranger, false)] {
        let core = dispatcher(EdgeConnectionRegistry::new());
        let log = Arc::new(SecretLog::default());
        let relay = Arc::new(Forwarded::default());
        core.set_command_signer(signer());
        core.set_secret_log(log.clone());
        core.set_remote(relay.clone());
        let answer = core.dispatch(step_through_a_hub(host)).await;
        assert_eq!(answer.is_ok(), sent);
        assert_eq!(relay.0.lock().unwrap().len(), usize::from(sent));
        let kept = log.kept.lock().unwrap();
        let names = ["deploy/key#pem", "registry/push#token"].map(String::from);
        let record = (node(), Some("run-1".to_string()), names.to_vec());
        // The one edge of this test is the hub and the host.
        assert_eq!(*kept, vec![record; if sent { 2 } else { 1 }]);
    }
}

/// zaru ITEM-821: a command is given at most 256 KiB of secrets together. One
/// with more is not sent, and nothing is recorded of it.
#[tokio::test]
async fn a_command_with_too_large_secrets_is_not_sent() {
    const KIB: usize = 1024;
    for (one, other, fits) in [
        (128 * KIB, 128 * KIB, true),
        (128 * KIB, 128 * KIB + 1, false),
        (KIB * KIB, 0, false),
    ] {
        let core = dispatcher(EdgeConnectionRegistry::new());
        let log = Arc::new(SecretLog::default());
        let relay = Arc::new(Forwarded::default());
        core.set_command_signer(signer());
        core.set_secret_log(log.clone());
        core.set_remote(relay.clone());
        let args = serde_json::json!({
            "command": "make",
            "secrets": { "a/b#c": "s".repeat(one), "d/e#f": "s".repeat(other) },
        });
        let answer = core
            .dispatch(DispatchRequest {
                args: crate::application::edge::json_value_to_prost_struct(args).unwrap(),
                ..step_with_secrets()
            })
            .await;
        assert_eq!(answer.is_ok(), fits, "{one} and {other}");
        assert_eq!(relay.0.lock().unwrap().len(), usize::from(fits));
        assert_eq!(log.kept.lock().unwrap().len(), usize::from(fits));
        if let Err(refused) = answer {
            assert!(refused.to_string().contains("256 KiB"), "{refused}");
        }
    }
}

/// zaru ITEM-907: what is for one enrolment of an edge is not sent to another,
/// of the same tenant too.
#[tokio::test]
async fn a_command_for_one_enrolment_is_not_sent_to_another() {
    let core = dispatcher(EdgeConnectionRegistry::new());
    let relay = Arc::new(Forwarded::default());
    core.set_command_signer(signer());
    core.set_remote(relay.clone());
    let edge = core.edge_repo.get(&node()).await.unwrap().unwrap();
    let now = edge.enrolment();
    let earlier = Enrolment {
        enrolled_at: now.enrolled_at - chrono::Duration::seconds(1),
        ..now.clone()
    };
    assert_eq!(
        core.dispatch_to(&earlier, call(b"")).await,
        Err(EdgeRouterError::EdgeUnavailable { node_id: node() })
    );
    assert!(relay.0.lock().unwrap().is_empty());
    core.dispatch_to(&now, call(b"")).await.unwrap();
    assert_eq!(relay.0.lock().unwrap().len(), 1);
}

/// zaru ITEM-1553: a caller is answered at its deadline, also while the vault
/// that would seal the cancel does not answer. No cancel is sent unsealed.
#[tokio::test(start_paused = true)]
async fn a_call_past_its_deadline_does_not_wait_for_the_seal_of_its_cancel() {
    let vault = StandIn::that(Vault::Signs);
    let issuer = opened(Some(SealVaultKey::Only), &vault).await.unwrap();
    let registry = EdgeConnectionRegistry::new();
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let _stream = registry.register(node(), tx);
    let core = dispatcher(registry);
    core.set_command_signer(Arc::new(EdgeCommandSigner::new(Arc::new(issuer))));

    let deadline = call(b"").deadline;
    let asked_at = tokio::time::Instant::now();
    let calling = tokio::spawn(async move { core.dispatch(call(b"")).await });
    let sent = rx.recv().await.unwrap().command;
    assert!(matches!(sent, Some(OutCmd::InvokeTool(_))));
    vault.becomes(Vault::NeverAnswers);

    assert_eq!(
        calling.await.unwrap(),
        Err(EdgeRouterError::Timeout(deadline))
    );
    assert!(asked_at.elapsed() < deadline + Duration::from_secs(1));
    tokio::time::sleep(2 * VAULT_ANSWER_LIMIT).await;
    assert!(rx.try_recv().is_err());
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
