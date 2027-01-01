// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Tells the store what a step prints and does while it runs (AEGIS ADR-050
//! E5; zaru ITEM-2054).
//!
//! The step is never held up: what it prints is put in memory, and a task of
//! its own writes that to the store every [`WRITE_EVERY`]. While the store
//! does not answer, the beginning and the newest output wait for it and what
//! is between them is left out.

use crate::domain::repository::RepositoryError;
use crate::domain::step_log::{
    Begun, LiveOutput, LogBatch, LogPiece, LogStream, NewTry, Server, StepEnd, StepLogs, StepPhase,
    KEPT_FIRST, KEPT_LAST, PIECE,
};
use crate::domain::workspace_secrets::{scrub, SecretRef};
use chrono::Utc;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout, Instant};
use tracing::warn;
use uuid::Uuid;

/// How long what a step prints is gathered before it is written.
const WRITE_EVERY: Duration = Duration::from_millis(500);
/// How long a step waits for its log to begin, and for its end to be written.
const STEP_WAITS: Duration = Duration::from_secs(5);
/// How long one write may take.
const WRITE_LIMIT: Duration = Duration::from_secs(30);
/// How long after a failed write it is tried again.
const TRY_AGAIN: Duration = Duration::from_secs(1);
/// How long the end of a step that is over is tried to be written.
const END_PATIENCE: Duration = Duration::from_secs(60);
/// What is left waiting when too much waits: what the store would keep of it.
const LEFT_WAITING: usize = (KEPT_FIRST + KEPT_LAST) as usize;
/// The most that waits to be written.
const MOST_WAITING: usize = LEFT_WAITING + 16 * PIECE;
/// The same in pieces, for a step that changes its stream at each word.
const LEFT_WAITING_PIECES: usize = 60 * 1024;
const MOST_WAITING_PIECES: usize = 64 * 1024;

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `text` on one line: a character that ends a line, controls a terminal or
/// turns the direction of the text stands as its escape, such as `\n`.
fn on_one_line(text: &str) -> String {
    let mut line = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
            line.extend(c.escape_default());
        } else {
            line.push(c);
        }
    }
    line
}

/// What was told and is not written yet.
#[derive(Default)]
struct Waiting {
    pieces: VecDeque<LogPiece>,
    bytes: usize,
    written: u64,
    stdout: Told,
    stderr: Told,
    phase: Option<(StepPhase, chrono::DateTime<Utc>)>,
    container: Option<(String, chrono::DateTime<Utc>)>,
    end: Option<StepEnd>,
}

/// How much of one of the step's streams the log was told, and how much of
/// what comes next it was told before.
#[derive(Default)]
struct Told {
    bytes: u64,
    again: u64,
}

impl Waiting {
    fn text(&mut self, stream: LogStream, text: &str) {
        let mut text = text;
        let told = match stream {
            LogStream::Aegis => None,
            LogStream::Stdout => Some(&mut self.stdout),
            LogStream::Stderr => Some(&mut self.stderr),
        };
        if let Some(told) = told {
            let known = usize::try_from(told.again).unwrap_or(usize::MAX);
            let known = text.floor_char_boundary(known.min(text.len()));
            told.again -= known as u64;
            text = &text[known..];
            told.bytes += text.len() as u64;
        }
        // PostgreSQL holds no NUL in a text.
        let whole;
        if text.contains('\0') {
            whole = text.replace('\0', "\u{FFFD}");
            text = &whole;
        }
        while !text.is_empty() {
            let room = match self.pieces.back() {
                Some(last) if last.stream == stream => PIECE.saturating_sub(last.text.len()),
                _ => 0,
            };
            let mut fits = text.floor_char_boundary(room.min(text.len()));
            if fits == 0 {
                fits = text.floor_char_boundary(PIECE.min(text.len()));
                self.pieces.push_back(LogPiece {
                    at: self.written,
                    stream,
                    time: Utc::now(),
                    text: text[..fits].to_string(),
                });
            } else if let Some(last) = self.pieces.back_mut() {
                last.text.push_str(&text[..fits]);
            }
            self.written += fits as u64;
            self.bytes += fits;
            text = &text[fits..];
        }
        self.leave_out();
    }

    /// Leave out the oldest of what waits after the beginning, which is
    /// [`KEPT_FIRST`] bytes or half the pieces that may be left waiting,
    /// whichever is less.
    fn leave_out(&mut self) {
        if self.bytes <= MOST_WAITING && self.pieces.len() <= MOST_WAITING_PIECES {
            return;
        }
        // Many at a time, for each time moves all that come after them.
        let oldest = self
            .pieces
            .partition_point(|piece| piece.at < KEPT_FIRST)
            .min(LEFT_WAITING_PIECES / 2);
        let mut to = oldest;
        // Never the last piece: the next text may be added to it.
        while to + 1 < self.pieces.len()
            && (self.bytes > LEFT_WAITING
                || self.pieces.len() - (to - oldest) > LEFT_WAITING_PIECES)
        {
            self.bytes -= self.pieces[to].text.len();
            to += 1;
        }
        self.pieces.drain(oldest..to);
    }

    /// All that waits, or None when nothing does.
    fn take(&mut self) -> Option<LogBatch> {
        let nothing = self.pieces.is_empty()
            && self.phase.is_none()
            && self.container.is_none()
            && self.end.is_none();
        if nothing {
            return None;
        }
        self.bytes = 0;
        Some(LogBatch {
            pieces: std::mem::take(&mut self.pieces).into(),
            written: self.written,
            stdout: self.stdout.bytes,
            stderr: self.stderr.bytes,
            phase: self.phase.take(),
            container: self.container.take(),
            end: self.end.clone(),
        })
    }
}

#[derive(Default)]
struct Shared {
    waiting: Mutex<Waiting>,
    /// Something waits to be written.
    changed: Notify,
    /// The try has ended: write what waits now.
    ended: Notify,
}

impl Shared {
    fn tell(&self, change: impl FnOnce(&mut Waiting)) {
        {
            let mut waiting = locked(&self.waiting);
            // Whatever is told after the end is not of this try.
            if waiting.end.is_some() {
                return;
            }
            change(&mut waiting);
        }
        self.changed.notify_one();
    }

    fn end(&self, exit_code: Option<i32>, error: Option<String>) {
        self.tell(|waiting| {
            waiting.end = Some(StepEnd {
                at: Utc::now(),
                exit_code,
                error,
            })
        });
        self.ended.notify_one();
    }
}

impl LiveOutput for Shared {
    fn text(&self, stream: LogStream, text: &str) {
        if !text.is_empty() {
            self.tell(|waiting| waiting.text(stream, text));
        }
    }

    fn begins_again(&self) {
        let mut waiting = locked(&self.waiting);
        waiting.stdout.again = waiting.stdout.bytes;
        waiting.stderr.again = waiting.stderr.bytes;
    }

    fn phase(&self, phase: StepPhase) {
        self.tell(|waiting| waiting.phase = Some((phase, Utc::now())));
    }

    fn container(&self, id: &str) {
        self.tell(|waiting| {
            let now = Utc::now();
            waiting.container = Some((id.to_string(), now));
            waiting.phase = Some((StepPhase::Running, now));
        });
    }
}

/// Write to `log` what `shared` is told, until its end is written.
async fn write_all(logs: Arc<dyn StepLogs>, log: Uuid, shared: Arc<Shared>) {
    loop {
        if locked(&shared.waiting).end.is_none() {
            shared.changed.notified().await;
            tokio::select! {
                () = sleep(WRITE_EVERY) => {}
                () = shared.ended.notified() => {}
            }
        }
        let Some(batch) = locked(&shared.waiting).take() else {
            continue;
        };
        let mut give_up: Option<Instant> = None;
        let mut warned = false;
        loop {
            let why = match timeout(WRITE_LIMIT, logs.write(log, &batch)).await {
                Ok(Ok(true)) => break,
                // Another try of the step has closed this one.
                Ok(Ok(false)) => return,
                Ok(Err(e)) => e.to_string(),
                Err(_elapsed) => format!("not within {} s", WRITE_LIMIT.as_secs()),
            };
            if !warned {
                warned = true;
                warn!(log = %log, error = %why, "a step's output could not be written; it is tried again");
            }
            if locked(&shared.waiting).end.is_some() {
                let until = *give_up.get_or_insert_with(|| Instant::now() + END_PATIENCE);
                if Instant::now() >= until {
                    warn!(log = %log, error = %why, "the end of a step's output was not written");
                    return;
                }
            }
            sleep(TRY_AGAIN).await;
        }
        if batch.end.is_some() {
            return;
        }
    }
}

/// The log of one try, while it is open.
struct OpenLog {
    shared: Arc<Shared>,
    writer: JoinHandle<()>,
}

impl OpenLog {
    fn new(logs: Arc<dyn StepLogs>, begun: &Begun) -> Self {
        let shared = Arc::new(Shared::default());
        {
            let mut waiting = locked(&shared.waiting);
            waiting.written = begun.written;
            waiting.stdout.bytes = begun.stdout;
            waiting.stderr.bytes = begun.stderr;
        }
        let writer = tokio::spawn(write_all(logs, begun.log, shared.clone()));
        Self { shared, writer }
    }

    async fn end(mut self, exit_code: Option<i32>, error: Option<String>) {
        self.shared.end(exit_code, error);
        // It goes on by itself when the step does not wait any longer.
        let _ = timeout(STEP_WAITS, &mut self.writer).await;
    }
}

impl Drop for OpenLog {
    /// Whoever waited for the step is gone, and the step with them. A try
    /// that was ended takes no second end.
    fn drop(&mut self) {
        self.shared.end(
            None,
            Some("The step was given up before it ended: nobody waits for it any more.".into()),
        );
    }
}

/// A step's logs: one for each of its tries, the last of them open. A step
/// whose log cannot be begun runs without one.
pub(crate) struct StepLog {
    logs: Option<Arc<dyn StepLogs>>,
    new: NewTry,
    secrets: OnceLock<HashMap<SecretRef, String>>,
    open: Mutex<Option<OpenLog>>,
}

impl StepLog {
    /// Begin the log of a step's first try in `logs`; without it, none is
    /// kept.
    pub(crate) async fn begin(logs: Option<Arc<dyn StepLogs>>, new: NewTry) -> Self {
        let step = Self {
            logs,
            new,
            secrets: OnceLock::new(),
            open: Mutex::new(None),
        };
        step.open_try(step.new.taken_over).await;
        step
    }

    async fn open_try(&self, taken_over: bool) {
        let Some(logs) = &self.logs else {
            return;
        };
        let new = NewTry {
            taken_over,
            ..self.new.clone()
        };
        let begun = timeout(STEP_WAITS, logs.begin(&new))
            .await
            .unwrap_or_else(|_elapsed| {
                Err(RepositoryError::Database(format!(
                    "not within {} s",
                    STEP_WAITS.as_secs()
                )))
            });
        let begun = match begun {
            Ok(begun) => begun,
            Err(e) => {
                warn!(run = %new.execution_id, state_name = %new.state_name, step_name = %new.step_name, error = %e, "a step's log could not be begun; the step runs without one");
                return;
            }
        };
        let open = OpenLog::new(logs.clone(), &begun);
        let Server { name, .. } = &new.server;
        let line = if begun.written > 0 {
            format!("\n[{name} was restarted and goes on with the step in its container.]\n")
        } else {
            format!(
                "[{name} runs the step {}, try {}, with the image {}.]\n",
                new.step_name, begun.attempt, new.image
            )
        };
        open.shared.text(LogStream::Aegis, &line);
        *locked(&self.open) = Some(open);
    }

    /// Where the step's runner tells what the step prints and does.
    pub(crate) fn live(&self) -> Option<Arc<dyn LiveOutput>> {
        locked(&self.open)
            .as_ref()
            .map(|open| open.shared.clone() as Arc<dyn LiveOutput>)
    }

    /// Take these values out of what AEGIS itself writes about the step.
    pub(crate) fn hide(&self, secrets: &HashMap<SecretRef, String>) {
        let _ = self.secrets.set(secrets.clone());
    }

    /// The try ended for `why` and the step is tried again: call
    /// [`Self::next_try`] when it is.
    pub(crate) async fn will_retry(&self, why: &str) {
        if let Some(live) = self.live() {
            live.phase(StepPhase::WaitingToRetry);
        }
        self.end(None, Some(why)).await;
    }

    pub(crate) async fn next_try(&self) {
        self.open_try(false).await;
    }

    /// The try has ended, with its command's exit code or without one.
    pub(crate) async fn end(&self, exit_code: Option<i32>, error: Option<&str>) {
        let Some(open) = locked(&self.open).take() else {
            return;
        };
        let error = error.map(|error| match self.secrets.get() {
            Some(secrets) => scrub(error, secrets),
            None => error.to_string(),
        });
        let line = match (exit_code, &error) {
            (_, Some(error)) => format!(
                "\n[The step ended without a result: {}]\n",
                on_one_line(error)
            ),
            (Some(code), None) => format!("\n[The step's command ended with exit code {code}.]\n"),
            (None, None) => String::new(),
        };
        open.shared.text(LogStream::Aegis, &line);
        open.end(exit_code, error).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn told(waiting: &Waiting) -> String {
        waiting.pieces.iter().map(|p| p.text.as_str()).collect()
    }

    /// The engine's log is read from its beginning after a restart, and what
    /// the last process told already is not kept twice.
    #[test]
    fn what_was_told_before_a_restart_is_not_told_twice() {
        let shared = Shared::default();
        locked(&shared.waiting).stdout.bytes = "one ─\n".len() as u64;
        shared.begins_again();
        shared.text(LogStream::Stdout, "one");
        shared.text(LogStream::Stderr, "warning\n");
        shared.text(LogStream::Stdout, " ─\ntwo\n");
        shared.text(LogStream::Stdout, "three\n");
        assert_eq!(told(&locked(&shared.waiting)), "warning\ntwo\nthree\n");
    }

    #[test]
    fn a_nul_is_written_as_a_character_the_store_holds() {
        let mut waiting = Waiting::default();
        waiting.text(LogStream::Stdout, "a\0b");
        assert_eq!(told(&waiting), "a\u{FFFD}b");
        assert_eq!((waiting.written, waiting.stdout.bytes), (5, 3));
    }

    #[test]
    fn a_step_that_changes_its_stream_at_each_word_is_kept_in_bounded_memory() {
        for length in [1, 100] {
            let mut waiting = Waiting::default();
            let word = "x".repeat(length);
            for _ in 0..100_000 {
                waiting.text(LogStream::Stdout, &word);
                waiting.text(LogStream::Stderr, &word);
            }
            let pieces = waiting.pieces.len();
            assert!(
                pieces <= MOST_WAITING_PIECES,
                "{pieces} pieces of {length} bytes wait"
            );
            assert!(waiting.bytes <= MOST_WAITING);
            assert_eq!(waiting.bytes, told(&waiting).len());
            assert_eq!(waiting.pieces[0].at, 0);
            let last = waiting.pieces.back().unwrap();
            assert_eq!(last.at + last.text.len() as u64, waiting.written);
        }
    }

    /// Why a step ended can be text from elsewhere, of several lines. It is
    /// one line of the log, and nothing in it is lost.
    #[tokio::test]
    async fn why_a_step_ended_is_one_line_of_its_log() {
        use crate::infrastructure::repositories::postgres_step_logs::InMemoryStepLogs;

        let logs = Arc::new(InMemoryStepLogs::default());
        let run = Uuid::new_v4();
        let tenant = crate::domain::tenant::TenantId::consumer();
        let step = StepLog::begin(
            Some(logs.clone()),
            NewTry {
                execution_id: run,
                tenant_id: tenant.clone(),
                state_name: "BUILD".into(),
                step_name: "compile".into(),
                call: None,
                taken_over: false,
                server: Server {
                    id: "node-1".into(),
                    name: "node-1".into(),
                },
                image: "alpine".into(),
                cpu_millis: None,
                memory: None,
            },
        )
        .await;
        step.end(
            None,
            Some("no such file\r\n[a second line]\n\u{1b}[2Jé\u{2028}end"),
        )
        .await;

        let tries = logs.tries_of(&tenant, run).await.unwrap();
        let written: String = logs
            .pieces(tries[0].log, 0, usize::MAX)
            .await
            .unwrap()
            .into_iter()
            .map(|piece| piece.text)
            .collect();
        let lines: Vec<&str> = written.lines().filter(|line| !line.is_empty()).collect();
        assert_eq!(
            lines,
            [
                "[node-1 runs the step compile, try 1, with the image alpine.]",
                r"[The step ended without a result: no such file\r\n[a second line]\n\u{1b}[2Jé\u{2028}end]",
            ]
        );
    }

    #[test]
    fn nothing_is_told_after_the_end() {
        let shared = Shared::default();
        shared.end(Some(0), None);
        shared.end(None, Some("given up".into()));
        shared.text(LogStream::Stdout, "late");
        let batch = locked(&shared.waiting).take().unwrap();
        assert!(batch.pieces.is_empty());
        assert_eq!(batch.end.unwrap().exit_code, Some(0));
    }
}
