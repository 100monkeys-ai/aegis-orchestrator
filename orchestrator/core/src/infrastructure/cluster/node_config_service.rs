// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A node's configuration file over gRPC (ADR-073 section 5b)
//!
//! Both sides of `NodeConfig.ReadLocalConfig`. It goes over the members' own
//! connection: mutual TLS where the cluster has it, and a `SealNodeEnvelope`
//! around the request. A node answers a member that holds a live lease, and
//! only for itself; what it answers was cleaned when it read the file
//! ([`LocalConfig::of_file`]).

use std::sync::Arc;

use anyhow::Context;
use chrono::DateTime;
use prost::Message;
use tonic::{Request, Response, Status};

use crate::application::cluster::refusal::told;
use crate::application::cluster::{LocalConfigs, PeerLocalConfigs};
use crate::domain::cluster::NodeId;
use crate::domain::cluster_membership::NodeLeaseRepository;
use crate::domain::local_config::LocalConfig;
use crate::infrastructure::aegis_node_config_proto::{
    node_config_client::NodeConfigClient, node_config_server::NodeConfig, LocalConfigFile,
    ReadLocalConfigInner, ReadLocalConfigRequest, ReadLocalConfigResponse,
};
use crate::infrastructure::cluster::node_envelope::{
    EnvelopeError, NodeEnvelopeVerifier, NodeKeys,
};
use crate::infrastructure::cluster::peer_transport::GrpcPeerTransport;

/// Answers the other members for this node.
pub struct NodeConfigService {
    me: NodeId,
    local_configs: Arc<LocalConfigs>,
    envelopes: Arc<NodeEnvelopeVerifier>,
    keys: Arc<dyn NodeKeys>,
    leases: Arc<dyn NodeLeaseRepository>,
}

impl NodeConfigService {
    /// `envelopes` is the process's one verifier, so that a nonce another
    /// service took is refused here.
    pub fn new(
        me: NodeId,
        local_configs: Arc<LocalConfigs>,
        envelopes: Arc<NodeEnvelopeVerifier>,
        keys: Arc<dyn NodeKeys>,
        leases: Arc<dyn NodeLeaseRepository>,
    ) -> Self {
        Self {
            me,
            local_configs,
            envelopes,
            keys,
            leases,
        }
    }
}

#[tonic::async_trait]
impl NodeConfig for NodeConfigService {
    async fn read_local_config(
        &self,
        request: Request<ReadLocalConfigRequest>,
    ) -> Result<Response<ReadLocalConfigResponse>, Status> {
        let request = request.into_inner();
        let envelope = request.envelope.ok_or(EnvelopeError::Missing)?;
        let from = self
            .envelopes
            .open(&envelope, self.keys.as_ref())
            .await?
            .node_id;
        let live = self
            .leases
            .leases()
            .await
            .map_err(|e| Status::unavailable(told("reading the cluster's leases", &e)))?
            .into_iter()
            .any(|lease| lease.node_id == from && lease.live);
        if !live {
            return Err(Status::permission_denied(
                "the asking node holds no live lease in this cluster",
            ));
        }
        let inner = ReadLocalConfigInner::decode(envelope.payload.as_slice())
            .map_err(|_| Status::invalid_argument("the request's payload does not read"))?;
        let me = self.me.0.to_string();
        if inner.target_node_id != me {
            return Err(Status::failed_precondition(
                "another node was asked; this one answers for itself alone",
            ));
        }
        let file = self.local_configs.own().map(|file| LocalConfigFile {
            content: file.content().to_string(),
            loaded_at: Some(prost_types::Timestamp {
                seconds: file.loaded_at().timestamp(),
                nanos: file.loaded_at().timestamp_subsec_nanos() as i32,
            }),
        });
        Ok(Response::new(ReadLocalConfigResponse { node_id: me, file }))
    }
}

#[async_trait::async_trait]
impl PeerLocalConfigs for GrpcPeerTransport {
    async fn local_config(
        &self,
        address: &str,
        node: NodeId,
    ) -> anyhow::Result<Option<LocalConfig>> {
        let inner = ReadLocalConfigInner {
            target_node_id: node.0.to_string(),
        };
        let envelope = self.envelope(inner.encode_to_vec()).await?;
        let answer = NodeConfigClient::new(self.channel(address).await?)
            .read_local_config(ReadLocalConfigRequest {
                envelope: Some(envelope),
            })
            .await
            .with_context(|| format!("ReadLocalConfig {address}"))?
            .into_inner();
        anyhow::ensure!(
            answer.node_id == node.0.to_string(),
            "another node answers at {address}"
        );
        let Some(file) = answer.file else {
            return Ok(None);
        };
        let loaded_at = file
            .loaded_at
            .and_then(|t| DateTime::from_timestamp(t.seconds, t.nanos.max(0) as u32))
            .context("the answer does not say when the file was read")?;
        Ok(Some(LocalConfig::from_peer(file.content, loaded_at)))
    }
}
