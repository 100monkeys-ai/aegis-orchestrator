// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What is read of what an agent prints in one try (ADR-027).
//!
//! The container of a try prints the agent's answer to stdout and its log to
//! stderr. Both are read into memory, and the answer travels on: into the
//! run's record, its events and the next step's input. So each has a limit,
//! counted in bytes as they arrive, however they are divided into lines.
//!
//! An answer is never shortened, since it would read as if it were whole: a
//! try that prints a longer one fails and says so. A long log keeps its
//! beginning and its end, as a workflow step's output does.

use crate::domain::runtime::RuntimeError;
use crate::domain::step_log::LogStream;
use crate::domain::step_output::{KeptOutput, StreamCapture};
use std::collections::HashMap;

/// How many times what is kept of stderr a try may write there. A program
/// that writes more is not logging, and reading on would never end.
const STDERR_READ_TIMES: u64 = 256;

/// The most bytes of an answer shown in the event that shows it as it is
/// printed. The bus keeps its last events in memory, those of every run.
const SHOWN_IN_AN_EVENT: usize = 64 * 1024;

/// How much of what a try prints is read and kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentOutputLimits {
    /// The most bytes a try may print to stdout.
    pub stdout_bytes: usize,
    /// The most bytes kept of what it writes to stderr.
    pub kept_stderr_bytes: usize,
}

impl Default for AgentOutputLimits {
    fn default() -> Self {
        Self {
            stdout_bytes: 2 * 1024 * 1024,
            kept_stderr_bytes: 256 * 1024,
        }
    }
}

/// The two streams of a try, as they are read.
pub struct AgentOutput {
    limits: AgentOutputLimits,
    stdout: Vec<u8>,
    stderr: StreamCapture,
    stderr_read: u64,
}

impl AgentOutput {
    pub fn new(limits: AgentOutputLimits) -> Self {
        let first = limits.kept_stderr_bytes / 4;
        Self {
            limits,
            stdout: Vec::new(),
            stderr: StreamCapture::of(
                &KeptOutput {
                    first,
                    last: limits.kept_stderr_bytes - first,
                    secrets: HashMap::new(),
                    live: None,
                },
                LogStream::Stderr,
            ),
            stderr_read: 0,
        }
    }

    /// Take in the next piece of stdout.
    ///
    /// # Errors
    ///
    /// The try has printed more than it may; it is to be stopped.
    pub fn take_stdout(&mut self, piece: &[u8]) -> Result<(), RuntimeError> {
        if self.stdout.len() + piece.len() > self.limits.stdout_bytes {
            return Err(answer_too_long(self.limits.stdout_bytes));
        }
        self.stdout.extend_from_slice(piece);
        Ok(())
    }

    /// Take in the next piece of stderr.
    ///
    /// # Errors
    ///
    /// The try has written more than is read of it; it is to be stopped.
    pub fn take_stderr(&mut self, piece: &[u8]) -> Result<(), RuntimeError> {
        self.stderr_read += piece.len() as u64;
        let most = STDERR_READ_TIMES * self.limits.kept_stderr_bytes as u64;
        if self.stderr_read > most {
            return Err(RuntimeError::ExecutionFailed(format!(
                "the agent wrote more than {most} bytes to its error output, the most one try \
                 may write there, so it was stopped"
            )));
        }
        self.stderr.take(piece);
        Ok(())
    }

    /// The try has ended: its answer, in one piece or none, and the lines of
    /// its log that are not blank, each with its line's end.
    ///
    /// # Errors
    ///
    /// The answer is longer than it may be once the bytes in it that are no
    /// text are replaced.
    pub fn finish(self) -> Result<(Vec<String>, Vec<String>), RuntimeError> {
        let stdout = String::from_utf8(self.stdout)
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
        if stdout.len() > self.limits.stdout_bytes {
            return Err(answer_too_long(self.limits.stdout_bytes));
        }
        let answer = if stdout.is_empty() {
            Vec::new()
        } else {
            vec![stdout]
        };
        let log = self.stderr.finish().text;
        let log = log
            .split_inclusive('\n')
            .filter(|line| !line.trim().is_empty())
            .map(str::to_string)
            .collect();
        Ok((answer, log))
    }
}

fn answer_too_long(most: usize) -> RuntimeError {
    RuntimeError::ExecutionFailed(format!(
        "the agent printed more than {most} bytes, the most one try may print, so it was \
         stopped; a long result is written to a file, and the answer names the file"
    ))
}

/// `answer` as the event shows it that is published while a run goes on: a
/// long one by its beginning and its end. The run's record has it whole.
pub fn shown_in_an_event(answer: &str) -> String {
    if answer.len() <= SHOWN_IN_AN_EVENT {
        return answer.to_string();
    }
    let first = answer.floor_char_boundary(SHOWN_IN_AN_EVENT / 4);
    let last = answer.ceil_char_boundary(answer.len() - SHOWN_IN_AN_EVENT / 4 * 3);
    format!(
        "{}\n[{} bytes left out here; the run's record has the whole answer.]\n{}",
        &answer[..first],
        last - first,
        &answer[last..]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: AgentOutputLimits = AgentOutputLimits {
        stdout_bytes: 100,
        kept_stderr_bytes: 40,
    };

    fn sentence(ended: Result<(), RuntimeError>) -> String {
        match ended {
            Err(RuntimeError::ExecutionFailed(sentence)) => sentence,
            other => panic!("not a failure with a sentence: {other:?}"),
        }
    }

    #[test]
    fn an_answer_up_to_the_limit_is_whole() {
        let answer = "─ the answer ".repeat(10);
        let answer = &answer[..answer.floor_char_boundary(100)];
        for size in [1, 2, 7, 100] {
            let mut output = AgentOutput::new(LIMITS);
            for piece in answer.as_bytes().chunks(size) {
                output.take_stdout(piece).expect("it fits");
            }
            let (kept, log) = output.finish().expect("it fits");
            assert_eq!(kept, vec![answer.to_string()], "in pieces of {size}");
            assert!(log.is_empty());
        }
    }

    #[test]
    fn a_longer_answer_is_refused_however_it_is_divided() {
        for size in [1, 7, 101] {
            let mut output = AgentOutput::new(LIMITS);
            let refused = [b'x'; 101]
                .chunks(size)
                .find_map(|piece| output.take_stdout(piece).err())
                .expect("the answer is refused");
            let said = sentence(Err(refused));
            assert!(said.contains("more than 100 bytes"), "{said}");
        }
    }

    /// A byte that is no text is replaced by three.
    #[test]
    fn an_answer_that_grows_past_the_limit_as_text_is_refused() {
        let mut output = AgentOutput::new(LIMITS);
        output.take_stdout(&[0xff; 60]).expect("60 bytes fit");
        let said = sentence(output.finish().map(|_| ()));
        assert!(said.contains("more than 100 bytes"), "{said}");
    }

    #[test]
    fn a_log_is_given_line_by_line() {
        let mut output = AgentOutput::new(LIMITS);
        output.take_stderr(b"one\n\ntw").expect("it is read");
        output.take_stderr(b"o\nthree").expect("it is read");
        let (answer, log) = output.finish().expect("it is read");
        assert!(answer.is_empty());
        assert_eq!(log, ["one\n", "two\n", "three"]);
    }

    #[test]
    fn a_long_log_keeps_its_ends_until_it_is_too_long_to_read() {
        let mut output = AgentOutput::new(LIMITS);
        output.take_stderr(b"it began\n").expect("it is read");
        for _ in 0..100 {
            output.take_stderr(&[b'x'; 100]).expect("it is read");
        }
        output.take_stderr(b"\nit ended").expect("it is read");
        let ended = output.take_stderr(&[b'x'; 40 * 256]);
        assert!(sentence(ended).contains("more than 10240 bytes"));

        let (_, log) = output.finish().expect("it is read");
        assert_eq!(log.first().map(String::as_str), Some("it began\n"));
        assert_eq!(log.last().map(String::as_str), Some("it ended"));
    }

    #[test]
    fn an_event_shows_a_long_answer_by_its_two_ends() {
        let fits = "é".repeat(SHOWN_IN_AN_EVENT / 2);
        assert_eq!(shown_in_an_event(&fits), fits);

        let long = format!("it began {}é it ended", "é".repeat(SHOWN_IN_AN_EVENT));
        let shown = shown_in_an_event(&long);
        assert!(shown.starts_with("it began é"));
        assert!(shown.ends_with("é it ended"));
        assert!(shown.contains(" bytes left out here"));
        assert!(shown.len() < SHOWN_IN_AN_EVENT + 200);
    }
}
