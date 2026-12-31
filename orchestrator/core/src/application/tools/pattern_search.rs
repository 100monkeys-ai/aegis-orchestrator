// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The search of `fs.grep` and `fs.glob`: a tenant's pattern over its files,
//! within a bounded time and one bounded answer.
//!
//! The pattern is compiled and matched apart from the threads that serve
//! everybody ([`work_apart`]), one file or one folder's names at a time. A
//! search that stops early gives what it has found and says that it stopped.

use std::sync::Arc;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{json, Value};

use crate::application::tool_invocation_service::ToolInvocationResult;
use crate::application::work_apart::{self, NotDone};
use crate::domain::seal_session::{CallerAnswer, InternalFailure, SealSessionError};
use crate::domain::shared_kernel::TenantId;
use crate::domain::text_pattern;

/// A search stops when it has found more than this many matches.
const MOST_MATCHES: usize = 1_000;

/// The most text the matches of one answer hold, in bytes.
const MOST_BYTES: usize = 1024 * 1024;

/// The most folders an answer names that could not be listed; it counts all.
const MOST_PASSED_OVER_NAMED: usize = 20;

/// How many characters of a line are shown.
const LONGEST_SHOWN: usize = 2_000;

/// A longer line is searched in pieces of this many bytes, so that the clock is
/// looked at between them. A match across two pieces is not found.
const LONGEST_PIECE: usize = 64 * 1024;

/// The same for a pattern that compiles to more than [`ORDINARY`]: it takes
/// longer over each byte.
const SHORT_PIECE: usize = 8 * 1024;

/// What an ordinary pattern compiles to at most, in bytes.
const ORDINARY: usize = 512 * 1024;

/// How long a search takes at most, the reading of its files included.
const LONGEST_SEARCH: Duration = Duration::from_secs(120);

/// How long the pattern of a search looks at texts at most.
const LONGEST_MATCHING: Duration = Duration::from_secs(10);

const FULL: &str = "there are more matches than one answer holds; narrow the pattern or the path";
const TOO_LONG: &str =
    "the search took too long and stopped before its end; narrow the pattern or the path";
const BUSY: &str =
    "the server was too busy to finish the search; try again in a moment or narrow the path";
const BROKE_OFF: &str = "the search broke off before its end; narrow the pattern or the path";

/// One search, and what it has found so far.
pub(super) struct Search {
    pattern: Arc<Regex>,
    /// How many bytes of a line the pattern looks at in one go.
    piece: usize,
    tenant: TenantId,
    began: Instant,
    /// How long the pattern has looked at texts.
    matching: Duration,
    matches: Vec<Value>,
    bytes: usize,
    /// How many folders could not be listed, and the first of them.
    passed_over: usize,
    passed_over_named: Vec<String>,
    stopped: Option<&'static str>,
}

impl Search {
    /// Begin a search by `tool` for `pattern`, which its caller wrote as a
    /// pattern of this `kind`.
    pub(super) async fn begin(
        tool: &'static str,
        kind: &str,
        pattern: String,
        tenant: TenantId,
    ) -> Result<Self, SealSessionError> {
        let (pattern, piece) = work_apart::run(&tenant, move || compiled(&pattern))
            .await
            .map_err(|why| not_done(tool, why))?
            .map_err(|why| {
                SealSessionError::InvalidArguments(format!("Invalid {kind} pattern: {why}"))
            })?;
        Ok(Self {
            pattern: Arc::new(pattern),
            piece,
            tenant,
            began: Instant::now(),
            matching: Duration::ZERO,
            matches: Vec::new(),
            bytes: 0,
            passed_over: 0,
            passed_over_named: Vec::new(),
            stopped: None,
        })
    }

    /// Whether the search is to look no further.
    pub(super) fn is_over(&mut self) -> bool {
        if self.stopped.is_none() && self.began.elapsed() >= LONGEST_SEARCH {
            self.stopped = Some(TOO_LONG);
        }
        self.stopped.is_some()
    }

    /// Look for the pattern in each line of `file`. A file that is not text
    /// holds no match.
    pub(super) async fn look_into(&mut self, file: &str, data: Vec<u8>) {
        let Ok(text) = String::from_utf8(data) else {
            return;
        };
        let pattern = Arc::clone(&self.pattern);
        let piece = self.piece;
        let time = LONGEST_MATCHING.saturating_sub(self.matching);
        let most = (MOST_MATCHES + 1).saturating_sub(self.matches.len());
        let look = move || matching_lines(&pattern, piece, &text, time, most);
        let looked = match work_apart::run(&self.tenant, look).await {
            Ok(looked) => looked,
            Err(why) => return self.cut_short(why),
        };
        self.matching += looked.took;
        for (number, line) in looked.lines {
            let bytes = file.len() + line.len();
            self.hold(
                json!({ "file": file, "line_number": number, "line": line }),
                bytes,
            );
        }
        if !looked.to_the_end && self.stopped.is_none() {
            self.stopped = Some(TOO_LONG);
        }
    }

    /// Look at the entries of a folder, each a path and the text of it that is
    /// matched.
    pub(super) async fn look_at(&mut self, entries: Vec<(String, String)>) {
        let pattern = Arc::clone(&self.pattern);
        let time = LONGEST_MATCHING.saturating_sub(self.matching);
        let look = move || {
            let began = Instant::now();
            let mut paths = Vec::new();
            for (path, matched) in entries {
                if began.elapsed() >= time {
                    return (paths, began.elapsed(), false);
                }
                if pattern.is_match(&matched) {
                    paths.push(path);
                }
            }
            (paths, began.elapsed(), true)
        };
        let (paths, took, to_the_end) = match work_apart::run(&self.tenant, look).await {
            Ok(looked) => looked,
            Err(why) => return self.cut_short(why),
        };
        self.matching += took;
        for path in paths {
            let bytes = path.len();
            self.hold(Value::String(path), bytes);
        }
        if !to_the_end && self.stopped.is_none() {
            self.stopped = Some(TOO_LONG);
        }
    }

    /// Note a `folder` that could not be listed: nothing in it was searched.
    pub(super) fn pass_over(&mut self, folder: String) {
        self.passed_over += 1;
        if self.passed_over_named.len() < MOST_PASSED_OVER_NAMED {
            self.passed_over_named.push(folder);
        }
    }

    /// Stop for a look that was not done, and keep what was found before it.
    fn cut_short(&mut self, why: NotDone) {
        self.stopped = Some(match why {
            NotDone::Busy => BUSY,
            NotDone::BrokeOff => BROKE_OFF,
        });
    }

    fn hold(&mut self, found: Value, bytes: usize) {
        if self.stopped.is_some() {
            return;
        }
        if self.bytes + bytes > MOST_BYTES {
            self.stopped = Some(FULL);
            return;
        }
        self.bytes += bytes;
        self.matches.push(found);
        if self.matches.len() > MOST_MATCHES {
            self.stopped = Some(FULL);
        }
    }

    pub(super) fn answer(self) -> ToolInvocationResult {
        let mut answer = json!({
            "status": "success",
            "count": self.matches.len(),
            "matches": self.matches,
            "skipped_folder_count": self.passed_over,
            "skipped_folders": self.passed_over_named,
        });
        if let Some(why) = self.stopped {
            answer["stopped"] = Value::String(why.to_string());
        }
        ToolInvocationResult::Direct(answer)
    }
}

fn not_done(tool: &str, why: NotDone) -> SealSessionError {
    SealSessionError::InternalError(format!("[AEGIS] {tool} was not finished: {why}"))
        .answered(CallerAnswer::Internal(InternalFailure::Server))
}

/// `pattern` compiled, and how many bytes of a line it looks at in one go.
fn compiled(pattern: &str) -> Result<(Regex, usize), String> {
    match text_pattern::compile_within(pattern, ORDINARY) {
        Ok(ordinary) => Ok((ordinary, LONGEST_PIECE)),
        Err(_) => Ok((text_pattern::compile(pattern)?, SHORT_PIECE)),
    }
}

struct Looked {
    /// The number of each line that matches, and what is shown of it.
    lines: Vec<(usize, String)>,
    took: Duration,
    /// Whether the time was enough.
    to_the_end: bool,
}

/// The first `most` lines of `text` that match, looked for no longer than
/// `time`, `piece` bytes of a line in one go.
fn matching_lines(
    pattern: &Regex,
    piece: usize,
    text: &str,
    time: Duration,
    most: usize,
) -> Looked {
    let began = Instant::now();
    let mut lines = Vec::new();
    for (at, line) in text.lines().enumerate() {
        if lines.len() >= most {
            break;
        }
        for piece in pieces(line, piece) {
            if began.elapsed() >= time {
                return Looked {
                    lines,
                    took: began.elapsed(),
                    to_the_end: false,
                };
            }
            if pattern.is_match(piece) {
                lines.push((at + 1, shown(line)));
                break;
            }
        }
    }
    Looked {
        lines,
        took: began.elapsed(),
        to_the_end: true,
    }
}

/// `line` in pieces of at most `longest` bytes; an empty line is one.
fn pieces(line: &str, longest: usize) -> impl Iterator<Item = &str> {
    let mut rest = Some(line);
    std::iter::from_fn(move || {
        let line = rest.take()?;
        if line.len() <= longest {
            return Some(line);
        }
        let end = (0..=longest)
            .rev()
            .find(|at| line.is_char_boundary(*at))
            .unwrap_or(0);
        let (piece, after) = line.split_at(end);
        rest = Some(after);
        Some(piece)
    })
}

fn shown(line: &str) -> String {
    let line = line.trim();
    match line.char_indices().nth(LONGEST_SHOWN) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_search_ends_with_its_time_and_says_so() {
        let pattern = Regex::new("a").expect("compiles");
        let looked = matching_lines(&pattern, SHORT_PIECE, "a\na\n", Duration::ZERO, 10);
        assert!(!looked.to_the_end);
        assert!(looked.lines.is_empty());
        let looked = matching_lines(&pattern, SHORT_PIECE, "a\nb\na\n", LONGEST_MATCHING, 10);
        assert!(looked.to_the_end);
        assert_eq!(looked.lines, [(1, "a".to_string()), (3, "a".to_string())]);
    }

    /// Other work holds the tenant's one place for longer than a search waits.
    #[tokio::test]
    async fn a_search_that_waits_in_vain_keeps_what_it_found() {
        let tenant = TenantId::new("t-waits").expect("a tenant");
        let mut search = Search::begin("fs.grep", "regex", "needle".to_string(), tenant.clone())
            .await
            .expect("the search begins");
        search.look_into("/a", b"a needle".to_vec()).await;

        let (end, ended) = std::sync::mpsc::channel::<()>();
        let (begin, begins) = tokio::sync::oneshot::channel();
        let other = move || {
            let _ = begin.send(());
            let _ = ended.recv();
        };
        tokio::spawn(async move { work_apart::run(&tenant, other).await });
        begins.await.expect("the other work begins");
        tokio::time::pause();
        tokio::join!(
            search.look_into("/b", b"a needle".to_vec()),
            tokio::time::advance(Duration::from_secs(60)),
        );
        drop(end);

        assert!(search.is_over());
        assert_eq!(search.matches.len(), 1);
        let why = search.stopped.expect("it says why it stopped");
        assert!(why.contains("busy"), "{why}");
    }

    #[test]
    fn a_line_is_taken_in_pieces_and_nothing_of_it_is_left_out() {
        let line = "é".repeat(SHORT_PIECE);
        assert!(pieces(&line, 1_001).all(|piece| piece.len() <= 1_001));
        assert_eq!(pieces(&line, 1_001).collect::<String>(), line);
        assert_eq!(pieces("", 1_001).count(), 1);
    }

    #[test]
    fn a_large_pattern_looks_at_less_in_one_go() {
        let (_, piece) = compiled("error|warning").expect("compiles");
        assert_eq!(piece, LONGEST_PIECE);
        let (_, piece) = compiled(r"\w{40}").expect("compiles");
        assert_eq!(piece, SHORT_PIECE);
        assert!(compiled(r"\w{150}").is_err());
    }
}
