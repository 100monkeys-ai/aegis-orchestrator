// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a run's container steps print, kept while they run (AEGIS ADR-050 E5;
//! zaru ITEM-2054).
//!
//! Each try of a step has one log: its standard output, its standard error
//! and AEGIS's own lines, in the order they came. A position in it is a count
//! of bytes from its beginning and never changes, so a reader goes on where
//! it stopped, whichever node answers. The step's secrets are taken out
//! before a log is told anything (see [`crate::domain::step_output`]).

use crate::domain::repository::RepositoryError;
use crate::domain::tenant::TenantId;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use uuid::Uuid;

/// The most bytes one piece of a log holds.
pub const PIECE: usize = 64 * 1024;
/// How much of the beginning of a try's log is kept.
pub const KEPT_FIRST: u64 = 4 * 1024 * 1024;
/// How much of the end of a try's log is kept.
pub const KEPT_LAST: u64 = 4 * 1024 * 1024;
/// The most pieces that are kept of the beginning of a try's log, and as many
/// of its end. A new piece begins whenever the step changes its stream.
pub const KEPT_PIECES_EACH_END: usize = 32 * 1024;
/// How many days after its end a try's log is kept.
pub const KEPT_DAYS: i64 = 14;

/// Who wrote a piece of a log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LogStream {
    /// AEGIS itself: which server took the step, why it is tried again.
    Aegis,
    Stdout,
    Stderr,
}

impl LogStream {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Aegis => "aegis",
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        [Self::Aegis, Self::Stdout, Self::Stderr]
            .into_iter()
            .find(|stream| stream.as_str() == name)
    }
}

/// What a try is doing, or was doing when it ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StepPhase {
    Preparing,
    PullingImage,
    Running,
    SavingResults,
    /// It has ended without a result, and the step is tried again.
    WaitingToRetry,
}

impl StepPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Preparing => "preparing",
            Self::PullingImage => "pulling_image",
            Self::Running => "running",
            Self::SavingResults => "saving_results",
            Self::WaitingToRetry => "waiting_to_retry",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        [
            Self::Preparing,
            Self::PullingImage,
            Self::Running,
            Self::SavingResults,
            Self::WaitingToRetry,
        ]
        .into_iter()
        .find(|phase| phase.as_str() == name)
    }
}

/// Told what a step prints and does while it runs. It never waits and never
/// fails: whatever becomes of what it is told, the step goes on.
pub trait LiveOutput: Send + Sync {
    /// The next text of `stream`, its secrets already taken out.
    fn text(&self, stream: LogStream, text: &str);
    /// The step's own streams are read from their beginning again: what was
    /// told of them already comes once more and is not kept twice.
    fn from_the_beginning(&self);
    fn phase(&self, phase: StepPhase);
    /// The step's process runs in the container `id`.
    fn container(&self, id: &str);
}

/// The node a try runs on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Server {
    pub id: String,
    pub name: String,
}

/// A try that begins.
#[derive(Debug, Clone)]
pub struct NewTry {
    /// The workflow execution.
    pub execution_id: Uuid,
    pub tenant_id: TenantId,
    pub state_name: String,
    pub step_name: String,
    /// The worker's call it is for.
    pub call: Option<String>,
    /// It goes on with the container of a try that a restart of the node cut
    /// off, so it goes on with that try's log.
    pub taken_over: bool,
    pub server: Server,
    pub image: String,
    pub cpu_millis: Option<u32>,
    pub memory: Option<String>,
}

/// Where a try that has begun stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Begun {
    pub log: Uuid,
    /// How often the run has entered the state, this time included.
    pub visit: u32,
    /// The try's number in this visit.
    pub attempt: u32,
    /// The position its next piece has.
    pub written: u64,
    /// How many bytes of the step's own streams its log was told already.
    pub stdout: u64,
    pub stderr: u64,
}

/// A piece of a log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogPiece {
    pub at: u64,
    pub stream: LogStream,
    pub time: DateTime<Utc>,
    pub text: String,
}

/// How a try ended: with its command's exit code, or without one and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepEnd {
    pub at: DateTime<Utc>,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
}

/// What a try's log is told at once. Telling it the same again changes
/// nothing.
#[derive(Debug, Clone, Default)]
pub struct LogBatch {
    pub pieces: Vec<LogPiece>,
    /// The log's length with this batch. Bytes before it that no piece holds
    /// are left out.
    pub written: u64,
    /// How many bytes of the step's own streams were told with this batch.
    pub stdout: u64,
    pub stderr: u64,
    pub phase: Option<(StepPhase, DateTime<Utc>)>,
    pub container: Option<(String, DateTime<Utc>)>,
    pub end: Option<StepEnd>,
}

/// A try as it is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TryRecord {
    pub log: Uuid,
    pub state_name: String,
    pub step_name: String,
    pub visit: u32,
    pub attempt: u32,
    pub phase: StepPhase,
    pub phase_since: DateTime<Utc>,
    pub server: Server,
    pub container_id: Option<String>,
    pub image: String,
    pub cpu_millis: Option<u32>,
    pub memory: Option<String>,
    pub accepted_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub ended_at: Option<DateTime<Utc>>,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    pub written: u64,
    pub left_out: u64,
    /// Its output was removed, being old.
    pub expired: bool,
}

/// Where the tries and their logs are kept.
#[async_trait]
pub trait StepLogs: Send + Sync {
    /// Begin a try. One of the same step that is still open is closed, unless
    /// this one takes it over.
    async fn begin(&self, new: &NewTry) -> Result<Begun, RepositoryError>;

    /// Add `batch` to `log`; false when its try has ended and takes no more.
    async fn write(&self, log: Uuid, batch: &LogBatch) -> Result<bool, RepositoryError>;

    /// The tries of the run `execution` of `tenant`, in the order they began.
    async fn tries_of(
        &self,
        tenant: &TenantId,
        execution: Uuid,
    ) -> Result<Vec<TryRecord>, RepositoryError>;

    /// The try whose log is `log`, if it is of `execution` of `tenant`.
    async fn find(
        &self,
        tenant: &TenantId,
        execution: Uuid,
        log: Uuid,
    ) -> Result<Option<TryRecord>, RepositoryError>;

    /// The pieces of `log` that hold anything at or after `from`, in order:
    /// some `most` bytes of them, and at least one if there is one.
    async fn pieces(
        &self,
        log: Uuid,
        from: u64,
        most: usize,
    ) -> Result<Vec<LogPiece>, RepositoryError>;

    /// Remove the output of tries that ended [`KEPT_DAYS`] before `now`, and
    /// of runs that are gone. Answers how many.
    async fn sweep(&self, now: DateTime<Utc>) -> Result<u64, RepositoryError>;
}

/// A stretch of a log that is not kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gap {
    pub at: u64,
    pub bytes: u64,
}

/// What a reader who asked from a position is answered.
#[derive(Debug, Clone)]
pub struct LogRead {
    pub pieces: Vec<LogPiece>,
    /// What is not kept between the position asked for and the first piece.
    pub left_out: Option<Gap>,
    /// The position to ask from next.
    pub next: u64,
    /// Nothing comes after `next`.
    pub ended: bool,
    pub expired: bool,
}

/// The answer to a reader of the try `kept` who asked from `from`, out of the
/// `pieces` the store has there: at most `most` bytes, but one piece at
/// least, and never two stretches with a gap between them. `run_ended` ends a
/// try that no node came back to close.
pub fn page(
    kept: &TryRecord,
    run_ended: bool,
    from: u64,
    pieces: Vec<LogPiece>,
    most: usize,
) -> LogRead {
    let mut read = LogRead {
        pieces: Vec::new(),
        left_out: None,
        next: from,
        ended: false,
        expired: kept.expired,
    };
    let mut bytes = 0;
    for mut piece in pieces {
        if piece.at + piece.text.len() as u64 <= read.next {
            continue;
        }
        if piece.at < read.next {
            let begun = (read.next - piece.at) as usize;
            let begun = piece.text.floor_char_boundary(begun);
            piece.text.drain(..begun);
            piece.at += begun as u64;
        }
        if !read.pieces.is_empty() && (piece.at > read.next || bytes + piece.text.len() > most) {
            break;
        }
        if piece.at > read.next {
            read.left_out = Some(Gap {
                at: read.next,
                bytes: piece.at - read.next,
            });
        }
        bytes += piece.text.len();
        read.next = piece.at + piece.text.len() as u64;
        read.pieces.push(piece);
    }
    if read.pieces.is_empty() && read.next < kept.written {
        read.left_out = Some(Gap {
            at: read.next,
            bytes: kept.written - read.next,
        });
        read.next = kept.written;
    }
    read.ended = (run_ended || kept.ended_at.is_some()) && read.next >= kept.written;
    read
}
