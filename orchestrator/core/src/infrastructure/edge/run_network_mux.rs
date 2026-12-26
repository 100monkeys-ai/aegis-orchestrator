// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Many connections over one stream, for a run whose containers are on an
//! edge host (ADR-117, Update of 2026-12-23, item 4; DEC-117 clause 11; zaru
//! ITEM-907).
//!
//! On a host-process node the network layer's sidecar reaches the core
//! through Unix sockets in the run's directory
//! ([`crate::infrastructure::network_layer`]). On an edge host the same
//! sidecar has the same sockets, and a [`Mux`] at each end carries every
//! connection made to them. The network layer is the same in both cases.
//!
//! **One slow connection holds up no other.** Each end may have [`WINDOW`]
//! bytes of a connection unanswered and then waits for credit, which the other
//! end gives as it writes them on. So [`Mux::receive`] never waits, and what a
//! connection can make this end hold is bounded.
//!
//! **The other end is not trusted.** One that sends past its window, credits
//! what was not sent, or opens a number that is not its to open has broken the
//! protocol ([`Violation`]), and its stream is to be closed.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, Semaphore};

/// The bytes of one connection an end may have sent and not seen credited.
pub const WINDOW: usize = 256 * 1024;
/// The connections one run may have open at once.
pub const MAX_CONNECTIONS: usize = 1024;
/// The most bytes one frame carries.
const CHUNK: usize = 32 * 1024;

/// Which of the run directory's sockets a connection is to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Socket {
    /// A container's connection or DNS message, to the network layer.
    Conn,
    /// The network layer's connection to a service of the run.
    Dial,
}

/// What a frame does to its connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    Open(Socket),
    Data(Vec<u8>),
    /// So many bytes were written on, and as many more may be sent.
    Credit(u32),
    /// The sender sends no more; the other end still may.
    Finish,
    /// The connection is over in both directions.
    Abort,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub connection: u32,
    pub act: Act,
}

/// Which end of the stream a [`Mux`] is. The edge opens odd connection
/// numbers and the orchestrator even ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    Edge,
    Orchestrator,
}

impl End {
    fn first(self) -> u32 {
        match self {
            End::Edge => 1,
            End::Orchestrator => 2,
        }
    }

    fn may_open(self, connection: u32) -> bool {
        connection != 0 && connection % 2 == self.first() % 2
    }

    fn other(self) -> End {
        match self {
            End::Edge => End::Orchestrator,
            End::Orchestrator => End::Edge,
        }
    }
}

/// The other end broke the protocol: its stream is to be closed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Violation {
    #[error("connection {0} is not the other end's to open")]
    NotItsToOpen(u32),
    #[error("more than {MAX_CONNECTIONS} connections are open")]
    TooManyConnections,
    #[error("connection {0} sent more than its window")]
    PastItsWindow(u32),
    #[error("connection {0} was credited with more than was sent")]
    CreditNotOwed(u32),
}

/// A connection the other end opened, to be answered with [`Mux::accept`] or
/// [`Mux::refuse`].
pub struct Opened {
    pub socket: Socket,
    connection: u32,
    line: Arc<Line>,
    inbox: mpsc::UnboundedReceiver<Act>,
}

/// One connection's account of bytes.
struct Line {
    /// The bytes this end may send now.
    credit: Semaphore,
    /// Sent and not credited yet.
    unanswered: AtomicUsize,
    /// Received and not written on yet.
    held: AtomicUsize,
}

impl Line {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            credit: Semaphore::new(WINDOW),
            unanswered: AtomicUsize::new(0),
            held: AtomicUsize::new(0),
        })
    }
}

struct Entry {
    line: Arc<Line>,
    /// Unbounded, and bounded in fact: `held` never passes [`WINDOW`].
    inbox: mpsc::UnboundedSender<Act>,
}

struct Table {
    next: Option<u32>,
    /// The highest number the other end has opened. Each is used once.
    last_opened: u32,
    open: HashMap<u32, Entry>,
    closed: bool,
}

/// One end of a stream that carries a run's connections. Dropping it ends
/// them all.
pub struct Mux {
    end: End,
    out: mpsc::Sender<Frame>,
    table: Arc<Mutex<Table>>,
}

impl Mux {
    /// An end that sends its frames to `out`. Whoever reads the stream gives
    /// each frame it brings to [`Self::receive`].
    pub fn new(end: End, out: mpsc::Sender<Frame>) -> Self {
        Self {
            end,
            out,
            table: Arc::new(Mutex::new(Table {
                next: Some(end.first()),
                last_opened: 0,
                open: HashMap::new(),
                closed: false,
            })),
        }
    }

    /// Open a connection to the other end's `socket` and carry `stream` over
    /// it until both directions are done.
    pub async fn open<S>(&self, socket: Socket, stream: S) -> io::Result<()>
    where
        S: AsyncRead + AsyncWrite + Send + 'static,
    {
        let line = Line::new();
        let (sender, inbox) = mpsc::unbounded_channel();
        let connection = {
            let mut table = self.table.lock();
            if table.closed {
                return Err(gone());
            }
            if table.open.len() >= MAX_CONNECTIONS {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    format!("the run has {MAX_CONNECTIONS} connections open"),
                ));
            }
            let connection = table.next.ok_or_else(gone)?;
            table.next = connection.checked_add(2);
            table.open.insert(
                connection,
                Entry {
                    line: line.clone(),
                    inbox: sender,
                },
            );
            connection
        };
        let open = Frame {
            connection,
            act: Act::Open(socket),
        };
        if self.out.send(open).await.is_err() {
            self.table.lock().open.remove(&connection);
            return Err(gone());
        }
        self.carry(connection, line, inbox, stream);
        Ok(())
    }

    /// Take one frame from the other end; it never waits. A connection the
    /// other end opens is answered to the caller, which connects it.
    pub fn receive(&self, frame: Frame) -> Result<Option<Opened>, Violation> {
        let Frame { connection, act } = frame;
        let mut table = self.table.lock();
        if table.closed {
            return Ok(None);
        }
        if let Act::Open(socket) = act {
            if !self.end.other().may_open(connection) || connection <= table.last_opened {
                return Err(Violation::NotItsToOpen(connection));
            }
            if table.open.len() >= MAX_CONNECTIONS * 2 {
                return Err(Violation::TooManyConnections);
            }
            table.last_opened = connection;
            let line = Line::new();
            let (sender, inbox) = mpsc::unbounded_channel();
            table.open.insert(
                connection,
                Entry {
                    line: line.clone(),
                    inbox: sender,
                },
            );
            return Ok(Some(Opened {
                socket,
                connection,
                line,
                inbox,
            }));
        }
        // One that has ended here may still have frames on their way.
        let Some(entry) = table.open.get(&connection) else {
            return Ok(None);
        };
        match &act {
            Act::Data(bytes) => {
                let held = entry.line.held.fetch_add(bytes.len(), Ordering::AcqRel);
                if held + bytes.len() > WINDOW {
                    return Err(Violation::PastItsWindow(connection));
                }
            }
            Act::Credit(bytes) => {
                let bytes = *bytes as usize;
                entry
                    .line
                    .unanswered
                    .fetch_update(Ordering::AcqRel, Ordering::Acquire, |sent| {
                        sent.checked_sub(bytes)
                    })
                    .map_err(|_| Violation::CreditNotOwed(connection))?;
                entry.line.credit.add_permits(bytes);
                return Ok(None);
            }
            Act::Open(_) | Act::Finish | Act::Abort => {}
        }
        // Its task may have just ended.
        let _ = entry.inbox.send(act);
        Ok(None)
    }

    /// Carry `stream` over a connection the other end opened.
    pub fn accept<S>(&self, opened: Opened, stream: S)
    where
        S: AsyncRead + AsyncWrite + Send + 'static,
    {
        self.carry(opened.connection, opened.line, opened.inbox, stream);
    }

    /// End a connection the other end opened and this one could not connect.
    pub async fn refuse(&self, opened: Opened) {
        self.table.lock().open.remove(&opened.connection);
        let abort = Frame {
            connection: opened.connection,
            act: Act::Abort,
        };
        let _ = self.out.send(abort).await;
    }

    /// End every connection: the stream is gone.
    pub fn close(&self) {
        let mut table = self.table.lock();
        table.closed = true;
        table.open.clear();
    }

    fn carry<S>(
        &self,
        connection: u32,
        line: Arc<Line>,
        inbox: mpsc::UnboundedReceiver<Act>,
        stream: S,
    ) where
        S: AsyncRead + AsyncWrite + Send + 'static,
    {
        let out = self.out.clone();
        let table = self.table.clone();
        tokio::spawn(async move {
            let (read, write) = tokio::io::split(stream);
            let done = tokio::try_join!(
                send_on(connection, &line, read, &out),
                write_on(connection, &line, write, inbox, &out),
            );
            table.lock().open.remove(&connection);
            if done.is_err() {
                let act = Act::Abort;
                let _ = out.send(Frame { connection, act }).await;
            }
        });
    }
}

impl Drop for Mux {
    fn drop(&mut self) {
        self.close();
    }
}

fn gone() -> io::Error {
    io::Error::new(
        io::ErrorKind::BrokenPipe,
        "the run's network stream is closed",
    )
}

/// What is read here goes to the other end, as far as its credit reaches.
async fn send_on<R: AsyncRead>(
    connection: u32,
    line: &Line,
    mut read: tokio::io::ReadHalf<R>,
    out: &mpsc::Sender<Frame>,
) -> io::Result<()> {
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = read.read(&mut buf).await?;
        let act = if n == 0 {
            Act::Finish
        } else {
            let credit = line.credit.acquire_many(n as u32).await;
            credit.map_err(|_| gone())?.forget();
            line.unanswered.fetch_add(n, Ordering::AcqRel);
            Act::Data(buf[..n].to_vec())
        };
        let frame = Frame { connection, act };
        out.send(frame).await.map_err(|_| gone())?;
        if n == 0 {
            return Ok(());
        }
    }
}

/// What the other end sent is written here, and credited once it is.
async fn write_on<W: AsyncWrite>(
    connection: u32,
    line: &Line,
    mut write: tokio::io::WriteHalf<W>,
    mut inbox: mpsc::UnboundedReceiver<Act>,
    out: &mpsc::Sender<Frame>,
) -> io::Result<()> {
    loop {
        match inbox.recv().await {
            Some(Act::Data(bytes)) => {
                write.write_all(&bytes).await?;
                line.held.fetch_sub(bytes.len(), Ordering::AcqRel);
                let act = Act::Credit(bytes.len() as u32);
                let frame = Frame { connection, act };
                out.send(frame).await.map_err(|_| gone())?;
            }
            Some(Act::Finish) => return write.shutdown().await,
            // Aborted by the other end, or the stream is closed.
            _ => return Err(gone()),
        }
    }
}
