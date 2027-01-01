// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A run's stream on the wire: [`FromEdge`] and [`ToEdge`] as the messages of
//! `aegis.edge_run.v1` (ADR-117, Update of 2026-12-23, item 4; zaru
//! ITEM-907).
//!
//! `hello` and `accepted` are not among them: they open the stream, and one
//! that comes later is refused as unreadable. So is a message of a kind this
//! build does not know.

use super::edge_runs::{FromEdge, ToEdge};
use super::run_network_mux::{Act, Frame, Socket};
use crate::domain::edge_run::ContainerEnd;
use crate::infrastructure::aegis_edge_run_proto as wire;
use crate::infrastructure::network_layer::forwarder::Listen;
use futures::stream::BoxStream;
use futures::Stream;
use std::collections::BTreeSet;
use std::pin::Pin;
use std::task::{Context, Poll};
use uuid::Uuid;

/// A stream to give to a call. A type of its own: in a `BoxStream<'static, _>`
/// the compiler loses the `'static` that tonic asks for, when the future that
/// makes the call has to be `Send`.
pub struct Outbound<T>(pub BoxStream<'static, T>);

impl<T> Stream for Outbound<T> {
    type Item = T;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<T>> {
        self.0.as_mut().poll_next(cx)
    }
}

impl From<Frame> for wire::SocketFrame {
    fn from(frame: Frame) -> Self {
        use wire::socket_frame::Act as Wire;
        let act = match frame.act {
            Act::Open(Socket::Conn) => Wire::Open(wire::Socket::Conn.into()),
            Act::Open(Socket::Dial) => Wire::Open(wire::Socket::Dial.into()),
            Act::Data(bytes) => Wire::Data(bytes),
            Act::Credit(bytes) => Wire::Credit(bytes),
            Act::Finish => Wire::Finish(wire::Finish {}),
            Act::Abort => Wire::Abort(wire::Abort {}),
        };
        Self {
            connection: frame.connection,
            act: Some(act),
        }
    }
}

impl TryFrom<wire::SocketFrame> for Frame {
    type Error = String;

    fn try_from(frame: wire::SocketFrame) -> Result<Self, String> {
        use wire::socket_frame::Act as Wire;
        let act = match frame.act.ok_or("a socket frame does nothing")? {
            Wire::Open(socket) => match wire::Socket::try_from(socket) {
                Ok(wire::Socket::Conn) => Act::Open(Socket::Conn),
                Ok(wire::Socket::Dial) => Act::Open(Socket::Dial),
                _ => return Err(format!("{socket} is no socket of a run")),
            },
            Wire::Data(bytes) => Act::Data(bytes),
            Wire::Credit(bytes) => Act::Credit(bytes),
            Wire::Finish(_) => Act::Finish,
            Wire::Abort(_) => Act::Abort,
            // One file of an ended container. This build orders no path of a
            // container, so no edge has one to send.
            Wire::OpenFile(_) => return Err("no file of a container was asked for".to_string()),
        };
        Ok(Self {
            connection: frame.connection,
            act,
        })
    }
}

impl From<FromEdge> for wire::FromEdge {
    fn from(message: FromEdge) -> Self {
        use wire::from_edge::Message;
        let message = match message {
            FromEdge::Socket(frame) => Message::Socket(frame.into()),
            FromEdge::ContainerEnded(end) => Message::ContainerEnded(wire::ContainerEnded {
                container_id: end.step.to_string(),
                exit_code: end.exit_code,
                stdout: end.stdout.into_bytes(),
                stderr: end.stderr.into_bytes(),
                duration_ms: end.duration_ms,
                error: end.error.unwrap_or_default(),
                // This build's order asks for no path of the container.
                files: Vec::new(),
            }),
        };
        Self {
            message: Some(message),
        }
    }
}

impl TryFrom<wire::FromEdge> for FromEdge {
    type Error = String;

    fn try_from(message: wire::FromEdge) -> Result<Self, String> {
        use wire::from_edge::Message;
        match message.message.ok_or("an unknown message")? {
            Message::Hello(_) => Err("a second hello".to_string()),
            Message::Socket(frame) => Ok(FromEdge::Socket(frame.try_into()?)),
            Message::ContainerEnded(end) => Ok(FromEdge::ContainerEnded(ContainerEnd {
                step: container_id(&end.container_id)?,
                exit_code: end.exit_code,
                stdout: String::from_utf8_lossy(&end.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&end.stderr).into_owned(),
                duration_ms: end.duration_ms,
                error: (!end.error.is_empty()).then_some(end.error),
            })),
        }
    }
}

impl From<ToEdge> for wire::ToEdge {
    fn from(message: ToEdge) -> Self {
        use wire::to_edge::Message;
        let message = match message {
            ToEdge::Socket(frame) => Message::Socket(frame.into()),
            ToEdge::Listens(ports) => {
                let mut listens = wire::Listens::default();
                for port in ports {
                    match port {
                        Listen::Tcp(port) => listens.tcp.push(port.into()),
                        Listen::Udp(port) => listens.udp.push(port.into()),
                    }
                }
                Message::Listens(listens)
            }
            ToEdge::ContainerEndedReceived(step) => {
                Message::ContainerEndedReceived(wire::ContainerEndedReceived {
                    container_id: step.to_string(),
                })
            }
        };
        Self {
            message: Some(message),
        }
    }
}

impl TryFrom<wire::ToEdge> for ToEdge {
    type Error = String;

    fn try_from(message: wire::ToEdge) -> Result<Self, String> {
        use wire::to_edge::Message;
        match message.message.ok_or("an unknown message")? {
            Message::Accepted(_) => Err("a second accepted".to_string()),
            Message::Socket(frame) => Ok(ToEdge::Socket(frame.try_into()?)),
            Message::Listens(listens) => {
                let port = |port: u32| {
                    u16::try_from(port).map_err(|_| format!("{port} is not a port number"))
                };
                let mut ports = BTreeSet::new();
                for tcp in listens.tcp {
                    ports.insert(Listen::Tcp(port(tcp)?));
                }
                for udp in listens.udp {
                    ports.insert(Listen::Udp(port(udp)?));
                }
                Ok(ToEdge::Listens(ports))
            }
            Message::ContainerEndedReceived(received) => Ok(ToEdge::ContainerEndedReceived(
                container_id(&received.container_id)?,
            )),
        }
    }
}

fn container_id(text: &str) -> Result<Uuid, String> {
    Uuid::try_parse(text).map_err(|_| "a container's id is not one".to_string())
}
