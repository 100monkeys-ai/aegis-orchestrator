// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The orders of an isolated run, as they reach its edge host (ADR-117,
//! Update of 2026-12-23, item 7; DEC-117 clause 10; zaru ITEM-907).
//!
//! An order is the one argument of a sealed `InvokeToolCommand` for
//! [`EDGE_RUN_TOOL`]. The command's own seal says that the controller sent
//! it, and not who asked: a person may have the controller send a host any
//! tool's name with any arguments. So the order is signed too, as a JWS of a
//! `typ` of its own, which the orchestrator gives to nothing else. A host
//! runs a container for that signature alone, and once: an order has an id of
//! its own, whatever command brings it. A step that ran a second time would
//! use its secrets a second time.

use super::command_seal::{
    edge_audience, open_seal, CommandSealError, ReplayGuard, EDGE_COMMAND_SEAL_LIFETIME_SECONDS,
};
use crate::domain::edge_run::{ContainerOrder, RunFiles, RunOrder, ServiceNetworkOrder};
use crate::infrastructure::seal::signature::SecurityTokenIssuer;
use serde::{Deserialize, Serialize};
use std::path::Path;
use uuid::Uuid;

/// The tool name an order's command carries.
pub const EDGE_RUN_TOOL: &str = "edge.run";

/// The JWS `typ` of an order.
pub const EDGE_RUN_ORDER_TYP: &str = "aegis-edge-run-order+jwt";

/// The label a host signs before a run's ticket (ADR-117, Update of
/// 2026-12-24). Every use of a host's key has a label of its own, with its
/// version, so that what is signed for one use is never the bytes of another.
pub const EDGE_RUN_TICKET_LABEL: &str = "aegis-edge-run-ticket-v1";

/// What a host signs to open a run's stream with `ticket`, and what whoever
/// takes the stream checks: the label, a zero byte, then the ticket.
pub fn ticket_to_sign(ticket: &str) -> Vec<u8> {
    let mut signed = Vec::with_capacity(EDGE_RUN_TICKET_LABEL.len() + 1 + ticket.len());
    signed.extend_from_slice(EDGE_RUN_TICKET_LABEL.as_bytes());
    signed.push(0);
    signed.extend_from_slice(ticket.as_bytes());
    signed
}

/// The file in an edge's state directory holding the ids of the orders it
/// took.
pub const USED_ORDERS_FILE: &str = "orders.used";

/// The argument of the command that holds the order.
const ORDER_ARG: &str = "order";

/// What a host is told to do.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum EdgeRunOrder {
    /// Make a run here. `ticket` opens its stream.
    Open { order: RunOrder, ticket: String },
    /// Take the files of a run that is here, or a part of them.
    Files { part: RunFiles },
    /// Run a container of a run that is here.
    Run { order: Box<ContainerOrder> },
    /// Stop a container, whether or not it is here.
    Stop { step: Uuid },
    /// Remove a run, whether or not it is here.
    Close { run: Uuid },
    /// Make a further service network of a run that is here.
    Join { order: ServiceNetworkOrder },
    /// Remove a further service network, whether or not it is here.
    Leave { run: Uuid, service: u32 },
}

impl std::fmt::Debug for EdgeRunOrder {
    /// An order may hold a run's secrets, so in a log it says which it is and
    /// no more.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Open { order, .. } => write!(f, "Open {{ run: {} }}", order.run),
            Self::Files { part } => write!(f, "Files {{ {part:?} }}"),
            Self::Run { order } => write!(f, "Run {{ run: {}, step: {} }}", order.run, order.step),
            Self::Stop { step } => write!(f, "Stop {{ step: {step} }}"),
            Self::Close { run } => write!(f, "Close {{ run: {run} }}"),
            Self::Join { order } => {
                write!(
                    f,
                    "Join {{ run: {}, service: {} }}",
                    order.run, order.service
                )
            }
            Self::Leave { run, service } => {
                write!(f, "Leave {{ run: {run}, service: {service} }}")
            }
        }
    }
}

/// `O` is the order: [`EdgeRunOrder`] as it is signed, and any JSON as it is
/// opened, so that what this build cannot read is told apart from what the
/// orchestrator did not sign.
#[derive(Serialize, Deserialize)]
struct OrderClaims<O> {
    iss: String,
    /// The one edge the order is for.
    aud: String,
    iat: i64,
    exp: i64,
    /// The order's own id: a host takes it once.
    jti: Uuid,
    order: O,
}

/// The arguments of the command that gives `order` to the edge `node_id`.
pub async fn order_args(
    issuer: &SecurityTokenIssuer,
    node_id: &str,
    order: EdgeRunOrder,
) -> anyhow::Result<serde_json::Value> {
    let now = chrono::Utc::now().timestamp();
    let claims = OrderClaims {
        iss: issuer.issuer().to_string(),
        aud: edge_audience(node_id),
        iat: now,
        exp: now + EDGE_COMMAND_SEAL_LIFETIME_SECONDS,
        jti: Uuid::new_v4(),
        order,
    };
    let signed = issuer.sign_typed(EDGE_RUN_ORDER_TYP, &claims).await?;
    Ok(serde_json::json!({ ORDER_ARG: signed }))
}

/// Reads the orders a host is given, each of them once, whether or not the
/// daemon restarts in between.
pub struct OrderReader {
    taken: ReplayGuard,
}

impl OrderReader {
    /// The reader of the edge whose state directory is `state_dir`, for a
    /// daemon that starts at `now`. One for each daemon: see [`ReplayGuard`].
    pub fn in_dir(state_dir: &Path, now: i64) -> Self {
        Self {
            taken: ReplayGuard::in_file(state_dir.join(USED_ORDERS_FILE), now),
        }
    }

    /// The order in `args`, checked against the keys this edge, `node_id`,
    /// pinned when it enrolled, or why it is refused. One this build cannot
    /// read whole is refused.
    pub fn read(
        &self,
        pinned: Option<&str>,
        node_id: &str,
        args: &serde_json::Value,
    ) -> Result<EdgeRunOrder, String> {
        let signed = args.get(ORDER_ARG).and_then(|order| order.as_str());
        let signed = signed.ok_or("the command holds no order")?;
        let claims: OrderClaims<serde_json::Value> =
            open_seal(pinned, node_id, signed.as_bytes(), EDGE_RUN_ORDER_TYP)
                .map_err(|e| format!("the order is not the orchestrator's: {e}"))?;
        // The decoder's own words may quote the order, and so a secret in it.
        let order = serde_json::from_value(claims.order)
            .map_err(|_| "this host's build cannot read the order")?;
        let now = chrono::Utc::now().timestamp();
        match self.taken.admit(&claims.jti.to_string(), claims.exp, now) {
            Ok(()) => Ok(order),
            Err(CommandSealError::Replayed) => Err("the order was already taken".to_string()),
            Err(why) => Err(format!("the order was not taken: {why}")),
        }
    }
}
