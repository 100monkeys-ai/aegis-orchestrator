// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The ticket an edge host opens a run's stream with (ADR-117, Update of
//! 2026-12-23, item 4; DEC-117 clause 11; zaru ITEM-907).
//!
//! The orchestrator gives it to the host inside the order that opens the run.
//! It says which run the stream is for, which host may open it, under which
//! enrolment, and which member of the cluster holds the run, so that whoever
//! takes the stream knows where it goes without asking a database. The host
//! adds its own signature: a ticket alone opens nothing.

use super::command_seal::{edge_audience, open_seal};
use super::runs_orders::ticket_to_sign;
use crate::domain::edge::{EdgeDaemonRepository, Enrolment};
use crate::domain::shared_kernel::{NodeId, TenantId};
use crate::infrastructure::seal::signature::SecurityTokenIssuer;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use chrono::{DateTime, Utc};
use ed25519_dalek::{Signature, VerifyingKey};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::warn;
use uuid::Uuid;

/// The JWS `typ` of a ticket.
pub const EDGE_RUN_TICKET_TYP: &str = "aegis-edge-run-ticket+jwt";

/// A ticket opens its run's stream again for as long as the run lives, and
/// nothing once the run is over: the run is looked up each time. So it lives
/// longer than any run.
const TICKET_LIFETIME_SECONDS: i64 = 30 * 24 * 60 * 60;

/// What a ticket says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ticket {
    /// The enrolment its run was placed on.
    pub edge: Enrolment,
    pub run: Uuid,
    /// The member of the cluster that holds the run.
    pub member: Uuid,
}

#[derive(Serialize, Deserialize)]
struct TicketClaims {
    iss: String,
    /// `edge:<node id>`: the one host that may use it.
    aud: String,
    iat: i64,
    exp: i64,
    /// The host's enrolment, with `aud`.
    tenant: TenantId,
    enrolled_at: DateTime<Utc>,
    run: Uuid,
    member: Uuid,
}

/// The hosts that are enrolled. All that a relay can check of a stream is
/// here: it holds no key of the orchestrator's.
#[derive(Clone)]
pub struct EnrolledHosts(Arc<dyn EdgeDaemonRepository>);

impl EnrolledHosts {
    pub fn new(edges: Arc<dyn EdgeDaemonRepository>) -> Self {
        Self(edges)
    }

    /// What `ticket` says, when its host is enrolled as it says there and
    /// `signature` is that host's own over the label, a zero byte and the
    /// ticket ([`ticket_to_sign`]; ADR-117, Update of 2026-12-24). One over
    /// the ticket alone is refused. Whether the orchestrator gave the ticket
    /// is not looked at. The refusal is for this side's log.
    pub async fn signed(&self, ticket: &str, signature: &[u8]) -> Result<Ticket, String> {
        let named = by_its_own_word(ticket).ok_or("it names no edge host")?;
        let edge = named.edge.node_id;
        // A revoked host has no record here (ADR-117 §C).
        let host = self.0.get(&edge).await;
        let host = host.map_err(|e| format!("edge host {edge} could not be read: {e}"))?;
        let host = host.ok_or_else(|| format!("edge host {edge} is not enrolled"))?;
        if host.enrolment() != named.edge {
            return Err(format!(
                "edge host {edge} was enrolled anew since its ticket was given"
            ));
        }
        let key = <[u8; 32]>::try_from(host.public_key.as_slice())
            .ok()
            .and_then(|key| VerifyingKey::from_bytes(&key).ok())
            .ok_or_else(|| format!("edge host {edge} has no readable key"))?;
        let signature = Signature::from_slice(signature).map_err(|e| e.to_string())?;
        key.verify_strict(&ticket_to_sign(ticket), &signature)
            .map_err(|_| format!("the signature is not edge host {edge}'s"))?;
        Ok(named)
    }

    /// Look `edge` up now and then `every` so often, and cancel the answer
    /// once it is revoked, or enrolled anew. The looking ends when the answer
    /// is cancelled. A database that does not answer says nothing against the
    /// host.
    pub fn watch(&self, edge: &Enrolment, every: Duration) -> CancellationToken {
        let cut = CancellationToken::new();
        let (edges, edge, ended) = (self.0.clone(), edge.clone(), cut.clone());
        tokio::spawn(async move {
            let mut look = tokio::time::interval(every);
            loop {
                tokio::select! {
                    _ = ended.cancelled() => return,
                    _ = look.tick() => {}
                }
                let Ok(host) = edges.get(&edge.node_id).await else {
                    continue;
                };
                if host.is_none_or(|host| host.enrolment() != edge) {
                    let edge = edge.node_id;
                    warn!(%edge, "an edge run's stream is cut: its host was revoked");
                    ended.cancel();
                    return;
                }
            }
        });
        cut
    }
}

/// Signs tickets, and reads the ones hosts bring back.
pub struct RunTickets {
    issuer: Arc<SecurityTokenIssuer>,
    hosts: EnrolledHosts,
}

impl RunTickets {
    pub fn new(issuer: Arc<SecurityTokenIssuer>, edges: Arc<dyn EdgeDaemonRepository>) -> Self {
        Self {
            issuer,
            hosts: EnrolledHosts::new(edges),
        }
    }

    pub fn hosts(&self) -> &EnrolledHosts {
        &self.hosts
    }

    pub async fn issue(&self, ticket: Ticket) -> anyhow::Result<String> {
        let now = chrono::Utc::now().timestamp();
        let claims = TicketClaims {
            iss: self.issuer.issuer().to_string(),
            aud: edge_audience(&ticket.edge.node_id.to_string()),
            iat: now,
            exp: now + TICKET_LIFETIME_SECONDS,
            tenant: ticket.edge.tenant_id,
            enrolled_at: ticket.edge.enrolled_at,
            run: ticket.run,
            member: ticket.member,
        };
        self.issuer.sign_typed(EDGE_RUN_TICKET_TYP, &claims).await
    }

    /// What `ticket` says, when this cluster signed it, `signature` is its
    /// host's own over the ticket's bytes, and the host is still enrolled as
    /// it was then. The refusal is for this side's log.
    ///
    /// Boxed, with the lifetime of what it reads named: a stream is taken on
    /// a task of its own, and the compiler does not see that an `async fn`
    /// holding these references may go to another thread.
    pub fn read<'a>(
        &'a self,
        ticket: &'a str,
        signature: &'a [u8],
    ) -> BoxFuture<'a, Result<Ticket, String>> {
        Box::pin(async move {
            let edge = self.hosts.signed(ticket, signature).await?.edge;
            let mut keys = self.issuer.jwks();
            keys["iss"] = serde_json::Value::String(self.issuer.issuer().to_string());
            let claims: TicketClaims = open_seal(
                Some(&keys.to_string()),
                &edge.node_id.to_string(),
                ticket.as_bytes(),
                EDGE_RUN_TICKET_TYP,
            )
            .map_err(|e| e.to_string())?;
            Ok(Ticket {
                edge,
                run: claims.run,
                member: claims.member,
            })
        })
    }
}

/// What a ticket says, whoever gave it.
fn by_its_own_word(ticket: &str) -> Option<Ticket> {
    let claims = ticket.split('.').nth(1)?;
    let claims = URL_SAFE_NO_PAD.decode(claims).ok()?;
    let claims: TicketClaims = serde_json::from_slice(&claims).ok()?;
    let edge = claims.aud.strip_prefix("edge:")?;
    Some(Ticket {
        edge: Enrolment {
            node_id: NodeId(Uuid::try_parse(edge).ok()?),
            tenant_id: claims.tenant,
            enrolled_at: claims.enrolled_at,
        },
        run: claims.run,
        member: claims.member,
    })
}
