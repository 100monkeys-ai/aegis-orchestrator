// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What is kept of what a container step prints (ADR-050).
//!
//! A step may print any amount. Its output travels with its run (the answer
//! to the worker, the run's events, its blackboard), so a long stream keeps
//! its beginning and its end, where a tool says what it started and how it
//! ended, and a line between them says how many bytes were left out.
//!
//! [`StreamCapture`] reads a stream piece by piece in bounded memory, and in
//! this order: the step's secrets are taken out, then the bytes are decoded,
//! then the text is cut. Each stage carries what a piece left unfinished into
//! the next one, so a secret or a character split over two pieces is whole
//! when it is looked at, and a cut never meets a secret. Whoever follows the
//! step while it runs is told the text before it is cut.

use crate::domain::step_log::{LiveOutput, LogStream};
use crate::domain::workspace_secrets::{scrubbed_as, SecretRef, SHORTEST_SCRUBBED};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

/// How much of the beginning of each stream a run's step keeps.
const STEP_FIRST: usize = 64 * 1024;
/// How much of the end of each stream a run's step keeps.
const STEP_LAST: usize = 192 * 1024;
/// How much of each stream a step the platform runs for itself keeps.
const PLATFORM_STEP: usize = 1024 * 1024;

/// What to keep of each of a step's two streams.
#[derive(Clone)]
pub struct KeptOutput {
    /// The most bytes kept of the beginning.
    pub first: usize,
    /// The most bytes kept of the end.
    pub last: usize,
    /// The values that are never kept, each by the reference shown instead.
    pub secrets: HashMap<SecretRef, String>,
    /// Who is told what the step prints and does while it runs.
    pub live: Option<Arc<dyn LiveOutput>>,
}

impl std::fmt::Debug for KeptOutput {
    /// Without the secrets' values.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeptOutput")
            .field("first", &self.first)
            .field("last", &self.last)
            .field("secrets", &self.secrets.len())
            .finish()
    }
}

impl KeptOutput {
    /// A run's step: its output goes into the run's record.
    pub fn of_a_run_step(secrets: HashMap<SecretRef, String>) -> Self {
        Self {
            first: STEP_FIRST,
            last: STEP_LAST,
            secrets,
            live: None,
        }
    }

    /// Tell `live` what the step prints and does while it runs.
    pub fn told_to(mut self, live: Arc<dyn LiveOutput>) -> Self {
        self.live = Some(live);
        self
    }

    /// A program whose result is what it printed last.
    pub fn both_ends() -> Self {
        Self {
            first: PLATFORM_STEP / 2,
            last: PLATFORM_STEP / 2,
            secrets: HashMap::new(),
            live: None,
        }
    }

    /// A step whose output is read as a whole. A longer output ends in the
    /// line that says what is missing, never in an end that reads as if the
    /// middle were there; it is then longer than [`KeptOutput::first`].
    pub fn beginning() -> Self {
        Self {
            first: PLATFORM_STEP,
            last: 0,
            secrets: HashMap::new(),
            live: None,
        }
    }
}

/// The line that stands for `bytes` left out. The worker, which may shorten
/// an output again, reads the number back.
fn left_out_line(bytes: u64) -> String {
    format!(
        "\n[{bytes} bytes left out here. AEGIS keeps the beginning and the end of a step's \
         output and no copy of the rest; to keep all of it, write it to a file and keep that \
         as an artifact.]\n"
    )
}

/// One stream of a step, read as it is written.
pub struct StreamCapture {
    secrets: SecretFilter,
    decoder: Decoder,
    kept: Ends,
    written: u64,
    live: Option<Arc<dyn LiveOutput>>,
    stream: LogStream,
}

/// What was read of a stream.
#[derive(Debug, Default)]
pub struct CapturedStream {
    /// What is kept of it.
    pub text: String,
    /// How many bytes the step wrote.
    pub written: u64,
}

impl StreamCapture {
    /// Read the step's `stream`.
    pub fn of(keep: &KeptOutput, stream: LogStream) -> Self {
        Self {
            secrets: SecretFilter::new(&keep.secrets),
            decoder: Decoder::default(),
            kept: Ends::new(keep.first, keep.last),
            written: 0,
            live: keep.live.clone(),
            stream,
        }
    }

    /// Take in the next piece of the stream, however it was divided.
    pub fn take(&mut self, piece: &[u8]) {
        self.written += piece.len() as u64;
        let Self {
            secrets,
            decoder,
            kept,
            live,
            stream,
            ..
        } = self;
        let (live, stream) = (live.as_deref(), *stream);
        let mut pass = |text: &str| {
            if let Some(live) = live {
                live.text(stream, text);
            }
            kept.take(text);
        };
        secrets.take(piece, &mut |bytes| decoder.take(bytes, &mut pass));
    }

    /// The stream has ended.
    pub fn finish(self) -> CapturedStream {
        let Self {
            mut secrets,
            mut decoder,
            mut kept,
            written,
            live,
            stream,
        } = self;
        let mut pass = |text: &str| {
            if let Some(live) = &live {
                live.text(stream, text);
            }
            kept.take(text);
        };
        secrets.finish(&mut |bytes| decoder.take(bytes, &mut pass));
        decoder.finish(&mut pass);
        CapturedStream {
            text: kept.finish(),
            written,
        }
    }
}

/// One value looked for in the stream, byte by byte (Knuth, Morris, Pratt).
struct Secret {
    value: Vec<u8>,
    shown: String,
    /// For each length of a matched beginning, the next shorter beginning
    /// that also ends there.
    shorter: Vec<usize>,
    /// How much of the value the stream's last bytes match.
    matched: usize,
}

impl Secret {
    fn new(value: &str, shown: String) -> Self {
        let value = value.as_bytes().to_vec();
        let mut shorter = vec![0; value.len() + 1];
        let mut length = 0;
        for at in 1..value.len() {
            while length > 0 && value[at] != value[length] {
                length = shorter[length];
            }
            if value[at] == value[length] {
                length += 1;
            }
            shorter[at + 1] = length;
        }
        Self {
            value,
            shown,
            shorter,
            matched: 0,
        }
    }

    /// Whether `byte` ends an occurrence of the value.
    fn ends_with(&mut self, byte: u8) -> bool {
        while self.matched > 0 && self.value[self.matched] != byte {
            self.matched = self.shorter[self.matched];
        }
        if self.value[self.matched] == byte {
            self.matched += 1;
        }
        let whole = self.matched == self.value.len();
        if whole {
            self.matched = self.shorter[self.matched];
        }
        whole
    }
}

/// A stretch of the stream that secrets cover, by its place in the stream.
struct Covered {
    from: u64,
    to: u64,
    /// The secret it begins with, which names it.
    secret: usize,
}

/// Takes every occurrence of each secret out of a stream. It holds back only
/// the bytes that may still turn out to begin one, so never more than the
/// longest secret and the piece at hand.
struct SecretFilter {
    secrets: Vec<Secret>,
    /// The bytes held back, and the place of the first of them.
    held: Vec<u8>,
    held_from: u64,
    /// The stretches found among them, in order, none touching another's.
    found: VecDeque<Covered>,
    /// The end of the last stretch passed on: nothing before it is.
    hidden_to: u64,
}

impl SecretFilter {
    fn new(secrets: &HashMap<SecretRef, String>) -> Self {
        Self {
            secrets: secrets
                .iter()
                .filter(|(_, value)| value.len() >= SHORTEST_SCRUBBED)
                .map(|(reference, value)| Secret::new(value, scrubbed_as(reference)))
                .collect(),
            held: Vec::new(),
            held_from: 0,
            found: VecDeque::new(),
            hidden_to: 0,
        }
    }

    fn take(&mut self, piece: &[u8], pass: &mut impl FnMut(&[u8])) {
        if self.secrets.is_empty() {
            return pass(piece);
        }
        let mut at = self.held_from + self.held.len() as u64;
        self.held.extend_from_slice(piece);
        for &byte in piece {
            at += 1;
            for index in 0..self.secrets.len() {
                if self.secrets[index].ends_with(byte) {
                    self.cover(at - self.secrets[index].value.len() as u64, at, index);
                }
            }
        }
        let undecided = self.secrets.iter().map(|s| s.matched).max().unwrap_or(0);
        self.pass_on(at - undecided as u64, pass);
    }

    fn finish(&mut self, pass: &mut impl FnMut(&[u8])) {
        self.pass_on(self.held_from + self.held.len() as u64, pass);
    }

    /// The secret `secret` stands from `from` to `to`, which is where the
    /// stream has been read to. Stretches that overlap become one.
    fn cover(&mut self, mut from: u64, to: u64, mut secret: usize) {
        if from < self.hidden_to {
            self.found.clear();
            self.hidden_to = to;
            return;
        }
        while let Some(last) = self.found.back().filter(|last| last.to > from) {
            if last.from < from {
                (from, secret) = (last.from, last.secret);
            }
            self.found.pop_back();
        }
        self.found.push_back(Covered { from, to, secret });
    }

    /// Pass on everything before `to`: no secret begins there any more that
    /// is not found.
    fn pass_on(&mut self, to: u64, pass: &mut impl FnMut(&[u8])) {
        let place = |at: u64| (at - self.held_from) as usize;
        let mut from = self.hidden_to.max(self.held_from);
        while let Some(next) = self.found.front().filter(|next| next.from < to) {
            pass(&self.held[place(from)..place(next.from)]);
            pass(self.secrets[next.secret].shown.as_bytes());
            from = next.to;
            self.hidden_to = from;
            self.found.pop_front();
        }
        if from < to {
            pass(&self.held[place(from)..place(to)]);
        }
        self.held.drain(..place(to));
        self.held_from = to;
    }
}

/// Decodes UTF-8 that arrives in pieces; what is not UTF-8 becomes U+FFFD.
#[derive(Default)]
struct Decoder {
    /// The beginning of a character whose rest has not come yet.
    begun: Vec<u8>,
}

impl Decoder {
    fn take(&mut self, piece: &[u8], pass: &mut impl FnMut(&str)) {
        let joined;
        let bytes = if self.begun.is_empty() {
            piece
        } else {
            self.begun.extend_from_slice(piece);
            joined = std::mem::take(&mut self.begun);
            &joined[..]
        };
        let mut read = 0;
        for chunk in bytes.utf8_chunks() {
            read += chunk.valid().len() + chunk.invalid().len();
            if !chunk.valid().is_empty() {
                pass(chunk.valid());
            }
            if chunk.invalid().is_empty() {
                continue;
            }
            let begun = read == bytes.len()
                && std::str::from_utf8(chunk.invalid()).is_err_and(|e| e.error_len().is_none());
            if begun {
                self.begun = chunk.invalid().to_vec();
            } else {
                pass("\u{FFFD}");
            }
        }
    }

    fn finish(self, pass: &mut impl FnMut(&str)) {
        if !self.begun.is_empty() {
            pass("\u{FFFD}");
        }
    }
}

/// The beginning and the end of a text, cut between characters.
struct Ends {
    most_first: usize,
    most_last: usize,
    first: String,
    first_full: bool,
    last: String,
    left_out: u64,
}

impl Ends {
    fn new(most_first: usize, most_last: usize) -> Self {
        Self {
            most_first,
            most_last,
            first: String::new(),
            first_full: false,
            last: String::new(),
            left_out: 0,
        }
    }

    fn take(&mut self, mut text: &str) {
        if !self.first_full {
            let fits = text.floor_char_boundary(self.most_first - self.first.len());
            self.first.push_str(&text[..fits]);
            text = &text[fits..];
            self.first_full = !text.is_empty();
        }
        self.last.push_str(text);
        // Not at every piece: each byte is moved once at most.
        if self.last.len() > 2 * self.most_last {
            self.leave_out();
        }
    }

    /// Leave out what comes before the end that is kept.
    fn leave_out(&mut self) {
        let from = self
            .last
            .ceil_char_boundary(self.last.len().saturating_sub(self.most_last));
        self.left_out += from as u64;
        self.last.drain(..from);
    }

    fn finish(mut self) -> String {
        self.leave_out();
        if self.left_out > 0 {
            self.first.push_str(&left_out_line(self.left_out));
        }
        self.first.push_str(&self.last);
        self.first
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keep(first: usize, last: usize, secrets: &[(&str, &str)]) -> KeptOutput {
        KeptOutput {
            first,
            last,
            secrets: secrets
                .iter()
                .map(|(name, value)| (SecretRef::parse(name).unwrap(), value.to_string()))
                .collect(),
            live: None,
        }
    }

    /// `output` as it is kept when it arrives in pieces of `size` bytes.
    fn captured(output: &[u8], size: usize, keep: &KeptOutput) -> String {
        let mut stream = StreamCapture::of(keep, LogStream::Stdout);
        for piece in output.chunks(size) {
            stream.take(piece);
        }
        let captured = stream.finish();
        assert_eq!(captured.written, output.len() as u64);
        captured.text
    }

    /// The text before the line, the bytes it names, and the text after it.
    fn parts(text: &str) -> (&str, u64, &str) {
        let at = text.find(" bytes left out here.").expect("the line");
        let open = text[..at].rfind("\n[").expect("its beginning");
        let close = at + text[at..].find("]\n").expect("its end") + 2;
        (
            &text[..open],
            text[open + 2..at].parse().unwrap(),
            &text[close..],
        )
    }

    #[test]
    fn an_output_that_fits_is_kept_as_it_is() {
        for text in ["", "one\ntwo ─ three\n", "exactly sixteen!"] {
            for size in 1..=5 {
                assert_eq!(captured(text.as_bytes(), size, &keep(8, 16, &[])), text);
            }
        }
    }

    #[test]
    fn a_long_output_keeps_both_ends_and_says_how_much_it_left_out() {
        for filler in ["x", "é", "─", "😀"] {
            let output = format!("it began\n{}\n97 passed\n", filler.repeat(5000));
            for size in [1, 7, 4096, 1 << 20] {
                let text = captured(output.as_bytes(), size, &keep(100, 301, &[]));
                let (first, left_out, last) = parts(&text);
                assert!(first.starts_with("it began\n") && last.ends_with("\n97 passed\n"));
                assert!(!text.contains('\u{FFFD}'), "a character was cut");
                assert!((97..=100).contains(&first.len()), "{}", first.len());
                assert!((298..=301).contains(&last.len()), "{}", last.len());
                assert_eq!(first.len() + left_out as usize + last.len(), output.len());
            }
        }
    }

    #[test]
    fn a_character_that_arrives_in_two_pieces_is_whole() {
        let text = "aé─😀z";
        for size in 1..=text.len() {
            assert_eq!(captured(text.as_bytes(), size, &keep(64, 64, &[])), text);
        }
    }

    #[test]
    fn bytes_that_are_no_text_read_as_they_do_in_one_piece() {
        let bytes = b"a\xffb\xe2\x94c\xf0\x9f\x98\xe2\x94\x80\xc3";
        for size in 1..=bytes.len() {
            assert_eq!(
                captured(bytes, size, &keep(64, 64, &[])),
                String::from_utf8_lossy(bytes)
            );
        }
    }

    /// Wherever the secret stands to the two cuts, and however the stream is
    /// divided, neither it nor half of it is kept.
    #[test]
    fn a_secret_on_the_edge_of_a_cut_leaves_nothing_of_itself() {
        let secret = "S3CR3T-é-0123456789";
        let keep = keep(40, 60, &[("ci#token", secret)]);
        for before in 0..300 {
            let output = format!("{}{secret}{}", ".".repeat(before), ".".repeat(300 - before));
            for size in [1, 3, 16, 4096] {
                let text = captured(output.as_bytes(), size, &keep);
                let (first, _, last) = parts(&text);
                for end in [first, last] {
                    let left = end.replace("[secret ci#token]", "");
                    // A cut may leave part of what stands for the secret.
                    assert!(
                        !left.contains("S3CR") && !left.contains("6789") && !left.contains('é'),
                        "{before} before, pieces of {size}: {end:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_secret_is_replaced_by_its_name_however_it_arrives() {
        let keep = keep(1024, 1024, &[("ci#token", "aabaac"), ("db#url", "ünï")]);
        let output = "aab aabaabaac ünï aabaac";
        for size in 1..=output.len() {
            assert_eq!(
                captured(output.as_bytes(), size, &keep),
                "aab aab[secret ci#token] [secret db#url] [secret ci#token]"
            );
        }
    }

    #[test]
    fn secrets_that_overlap_are_hidden_together() {
        let keep = keep(
            1024,
            1024,
            &[("a#a", "abcdef"), ("b#b", "efghijk"), ("c#c", "cdef")],
        );
        for (output, text) in [
            ("<abcdefghijk>", "<[secret a#a]>"),
            ("<abcdef>", "<[secret a#a]>"),
            ("<xxcdefghijk>", "<xx[secret c#c]>"),
            ("<abcde", "<abcde"),
        ] {
            for size in 1..=output.len() {
                assert_eq!(captured(output.as_bytes(), size, &keep), text, "{size}");
            }
        }
        // One that overlaps itself for as long as the stream lasts.
        let text = captured(&[b'q'; 10_000], 7, &self::keep(64, 64, &[("q#q", "qqqqq")]));
        assert_eq!(text, "[secret q#q]");
    }

    #[test]
    fn a_stream_of_any_length_is_read_in_bounded_memory() {
        let secret = "k".repeat(5000);
        let keep = keep(64 * 1024, 192 * 1024, &[("ci#token", &secret)]);
        let mut stream = StreamCapture::of(&keep, LogStream::Stdout);
        let piece = format!("{}\n", "k".repeat(4999)).repeat(4);
        for _ in 0..2000 {
            stream.take(piece.as_bytes());
            assert!(stream.secrets.held.capacity() < 128 * 1024);
            assert!(stream.kept.first.capacity() <= 128 * 1024);
            assert!(stream.kept.last.capacity() <= 1024 * 1024);
        }
        assert_eq!(stream.finish().written, 2000 * piece.len() as u64);
    }

    /// Whoever reads such an output as a whole tells a cut one by its length.
    #[test]
    fn a_beginning_that_was_cut_is_longer_than_one_that_was_not() {
        let keep = KeptOutput::beginning();
        let fits = "─".repeat(keep.first / 3);
        assert_eq!(captured(fits.as_bytes(), 4096, &keep), fits);
        let text = captured(format!("{fits}──").as_bytes(), 4096, &keep);
        assert!(text.len() > keep.first);
        let (first, left_out, last) = parts(&text);
        assert_eq!((first, left_out, last), (&*fits, 6, ""));
    }

    #[test]
    fn a_kept_output_shows_no_secret_when_it_is_printed() {
        let shown = format!("{:?}", keep(1, 2, &[("ci#token", "S3CR3T")]));
        assert_eq!(shown, "KeptOutput { first: 1, last: 2, secrets: 1 }");
    }
}
