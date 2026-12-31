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
use std::ops::Range;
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

/// What a cut says to a step, which can keep a file as an artifact. The worker,
/// which may shorten an output again, knows the line by these words.
const OF_A_STEP: &str = "AEGIS keeps the beginning and the end of a step's output and no copy of the rest; to keep all of it, write it to a file and keep that as an artifact.";
/// What a cut says to a command on a host, which can keep none.
const OF_A_COMMAND: &str =
    "AEGIS keeps the beginning and the end of a command's output and no copy of the rest.";

/// The line that stands for `bytes` left out, with the words for whose output
/// it is.
fn left_out_line(bytes: u64, words: &str) -> String {
    format!("\n[{bytes} bytes left out here. {words}]\n")
}

/// Each such line of `text`: where it stands, and the bytes it names.
fn left_out_lines(text: &str) -> Vec<(Range<usize>, u64)> {
    let mut lines = Vec::new();
    let mut at = 0;
    while let Some(open) = text[at..].find("\n[").map(|found| found + at) {
        at = open + 1;
        let named = &text[open + 2..];
        let digits = named.bytes().take_while(u8::is_ascii_digit).count();
        let Ok(bytes) = named[..digits].parse::<u64>() else {
            continue;
        };
        let line = [OF_A_STEP, OF_A_COMMAND]
            .map(|words| left_out_line(bytes, words))
            .into_iter()
            .find(|line| text[open..].starts_with(line));
        if let Some(line) = line {
            at = open + line.len();
            lines.push((open..at, bytes));
        }
    }
    lines
}

/// `text`, a command's output that may have been cut already, with at most
/// `first` bytes of its beginning and `last` of its end. The line of an earlier
/// cut is kept whole or counted into the new one, so the number stays true.
pub fn cut_again(text: &str, first: usize, last: usize) -> String {
    if text.len() <= first.saturating_add(last) {
        return text.to_string();
    }
    let mut head = text.floor_char_boundary(first);
    let mut tail = text.ceil_char_boundary(text.len() - last);
    let (mut earlier, mut lines) = (0u64, 0);
    for (line, bytes) in left_out_lines(text) {
        if line.start < tail && line.end > head {
            head = head.min(line.start);
            tail = tail.max(line.end);
            earlier = earlier.saturating_add(bytes);
            lines += line.len();
        }
    }
    let left_out = earlier.saturating_add((tail - head - lines) as u64);
    let line = left_out_line(left_out, OF_A_COMMAND);
    format!("{}{line}{}", &text[..head], &text[tail..])
}

/// Values that are taken out of any number of texts, and each line of one. What
/// finds them is made once: that is what takes time and memory.
pub struct HiddenValues(Arc<Known>);

impl HiddenValues {
    pub fn new(secrets: &HashMap<SecretRef, String>) -> Self {
        let mut secrets = named(secrets);
        secrets.extend(lines_of(&secrets));
        Self(Arc::new(Known::new(secrets)))
    }

    /// All of `text` with each value replaced by its name.
    pub fn taken_out_of(&self, text: &str) -> String {
        if text.is_empty() || self.0.secrets.is_empty() {
            return text.to_string();
        }
        let mut left = Vec::with_capacity(text.len());
        let mut filter = SecretFilter::of(self.0.clone());
        filter.take(text.as_bytes(), &mut |bytes| left.extend_from_slice(bytes));
        filter.finish(&mut |bytes| left.extend_from_slice(bytes));
        String::from_utf8_lossy(&left).into_owned()
    }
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

    /// Hide each line of a secret of several lines too, where it stands
    /// alone: a program may print one line of a key.
    pub fn each_line_hidden(mut self) -> Self {
        self.secrets.hide_lines();
        self
    }

    /// It is the output of a command on a host, not of a run's step: where it
    /// is cut, no artifact is advised.
    pub fn of_a_command(mut self) -> Self {
        self.kept.words = OF_A_COMMAND;
        self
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

/// One value looked for in the stream.
#[derive(Clone)]
struct Secret {
    value: Vec<u8>,
    shown: String,
}

impl Secret {
    fn new(value: &str, shown: String) -> Self {
        Self {
            value: value.as_bytes().to_vec(),
            shown,
        }
    }
}

/// The `secrets` that are long enough to be looked for.
fn named(secrets: &HashMap<SecretRef, String>) -> Vec<Secret> {
    secrets
        .iter()
        .filter(|(_, value)| value.len() >= SHORTEST_SCRUBBED)
        .map(|(reference, value)| Secret::new(value, scrubbed_as(reference)))
        .collect()
}

/// Each line of those of `secrets` that have several, by the same name.
fn lines_of(secrets: &[Secret]) -> Vec<Secret> {
    let mut lines = Vec::new();
    for secret in secrets {
        let value = String::from_utf8_lossy(&secret.value);
        for line in value.lines() {
            if line.len() >= SHORTEST_SCRUBBED && line.len() < value.len() {
                lines.push(Secret::new(line, secret.shown.clone()));
            }
        }
    }
    lines
}

/// The values looked for, and what finds them.
struct Known {
    secrets: Vec<Secret>,
    search: Search,
}

impl Known {
    fn new(secrets: Vec<Secret>) -> Self {
        Self {
            search: Search::new(&secrets),
            secrets,
        }
    }
}

/// A beginning of one or more of the values, as a [`Search`] holds it; the
/// first one is the empty beginning. Others are named by their place there, so
/// a 0 stands for the empty one, or for none.
#[derive(Clone, Copy, Default)]
struct Beginning {
    /// Its last byte.
    byte: u8,
    /// The first of the beginnings that are one byte longer.
    longer: u32,
    /// The next of those that are one byte longer than the same one.
    beside: u32,
    /// The longest shorter beginning that it ends with.
    shorter: u32,
    /// The longest value that it ends with.
    ends: Option<u32>,
    /// How many of its last bytes may still turn out to begin a value.
    open: u32,
}

/// Looks for all values at once, byte by byte (Aho and Corasick), so a byte
/// costs the same however many values there are.
struct Search {
    beginnings: Vec<Beginning>,
    /// The beginnings of one byte, by that byte: most bytes of a stream ask
    /// for one.
    of_one: Vec<u32>,
}

impl Search {
    fn new(secrets: &[Secret]) -> Self {
        let mut search = Self {
            beginnings: vec![Beginning::default()],
            of_one: vec![0; 256],
        };
        for (index, secret) in secrets.iter().enumerate() {
            search.add(&secret.value, index as u32);
        }
        search.link();
        search
    }

    fn beginning(&self, at: u32) -> Beginning {
        self.beginnings[at as usize]
    }

    fn add(&mut self, value: &[u8], index: u32) {
        let mut at = 0;
        for &byte in value {
            let mut longer = self.longer_by(at, byte);
            if longer == 0 {
                longer = self.beginnings.len() as u32;
                let beside = std::mem::replace(&mut self.beginnings[at as usize].longer, longer);
                self.beginnings.push(Beginning {
                    byte,
                    beside,
                    ..Beginning::default()
                });
                if at == 0 {
                    self.of_one[usize::from(byte)] = longer;
                }
            }
            at = longer;
        }
        let ends = &mut self.beginnings[at as usize].ends;
        *ends = ends.or(Some(index));
    }

    /// Fill in what each beginning ends with, the shorter ones first.
    fn link(&mut self) {
        let mut next = VecDeque::from([(0, 0)]);
        while let Some((at, length)) = next.pop_front() {
            let mut longer = self.beginning(at).longer;
            while longer != 0 {
                let shorter = match at {
                    0 => 0,
                    _ => self.after(self.beginning(at).shorter, self.beginning(longer).byte),
                };
                let ending = self.beginning(shorter);
                let this = &mut self.beginnings[longer as usize];
                this.shorter = shorter;
                this.ends = this.ends.or(ending.ends);
                this.open = if this.longer == 0 {
                    ending.open
                } else {
                    length + 1
                };
                next.push_back((longer, length + 1));
                longer = this.beside;
            }
        }
    }

    /// The beginning that is `at` and `byte`, or 0.
    fn longer_by(&self, at: u32, byte: u8) -> u32 {
        if at == 0 {
            return self.of_one[usize::from(byte)];
        }
        let mut longer = self.beginning(at).longer;
        while longer != 0 && self.beginning(longer).byte != byte {
            longer = self.beginning(longer).beside;
        }
        longer
    }

    /// The longest beginning that `at` and `byte` end with.
    fn after(&self, mut at: u32, byte: u8) -> u32 {
        loop {
            let longer = self.longer_by(at, byte);
            if longer != 0 || at == 0 {
                return longer;
            }
            at = self.beginning(at).shorter;
        }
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
    known: Arc<Known>,
    /// The longest beginning that the stream's last bytes are.
    at: u32,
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
        Self::of(Arc::new(Known::new(named(secrets))))
    }

    /// Look for what is `known`, from the beginning of a stream.
    fn of(known: Arc<Known>) -> Self {
        Self {
            known,
            at: 0,
            held: Vec::new(),
            held_from: 0,
            found: VecDeque::new(),
            hidden_to: 0,
        }
    }

    /// Look for each line of the secrets as well, by the same name.
    fn hide_lines(&mut self) {
        let mut secrets = self.known.secrets.clone();
        secrets.extend(lines_of(&secrets));
        self.known = Arc::new(Known::new(secrets));
    }

    fn take(&mut self, piece: &[u8], pass: &mut impl FnMut(&[u8])) {
        let known = self.known.clone();
        if known.secrets.is_empty() {
            return pass(piece);
        }
        let mut at = self.held_from + self.held.len() as u64;
        self.held.extend_from_slice(piece);
        for &byte in piece {
            at += 1;
            self.at = known.search.after(self.at, byte);
            // The longest value that ends here. The others are parts of it.
            if let Some(index) = known.search.beginning(self.at).ends {
                let index = index as usize;
                self.cover(at - known.secrets[index].value.len() as u64, at, index);
            }
        }
        let open = known.search.beginning(self.at).open;
        self.pass_on(at - u64::from(open), pass);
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
            pass(self.known.secrets[next.secret].shown.as_bytes());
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
    /// What the line for the rest says.
    words: &'static str,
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
            words: OF_A_STEP,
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
            let line = left_out_line(self.left_out, self.words);
            self.first.push_str(&line);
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

    /// A line of a secret is hidden alone, and the whole of it still as one.
    #[test]
    fn each_line_of_a_secret_is_hidden_alone_and_together() {
        let keep = keep(1024, 1024, &[("ci#key", "BEGIN\nabcdef\nxy\nEND.")]);
        for (output, text) in [
            ("<abcdef>", "<[secret ci#key]>"),
            ("<BEGIN\nabcdef>", "<[secret ci#key]\n[secret ci#key]>"),
            ("<BEGIN\nabcdef\nxy\nEND.>", "<[secret ci#key]>"),
            // Too short to be looked for alone.
            ("<xy>", "<xy>"),
        ] {
            for size in 1..=output.len() {
                let mut stream = StreamCapture::of(&keep, LogStream::Stdout).each_line_hidden();
                for piece in output.as_bytes().chunks(size) {
                    stream.take(piece);
                }
                assert_eq!(stream.finish().text, text, "{output:?} in {size}");
            }
        }
    }

    /// The search costs the same for each byte however many lines a secret
    /// has: looked for one by one, these take many times as long.
    #[test]
    fn a_secret_of_thousands_of_lines_does_not_slow_the_reading() {
        let lines: Vec<String> = (0..8000).map(|n| format!("line-{n:05}-of-a-key")).collect();
        let keep = keep(1024, 1024, &[("ci#key", &lines.join("\n"))]);
        let mut output = "an ordinary line of a build\n".repeat(10_000);
        output.push_str("line-07999-of-a-key\nline-07999-of-another\n");
        let began = std::time::Instant::now();
        let mut stream = StreamCapture::of(&keep, LogStream::Stdout).each_line_hidden();
        for piece in output.as_bytes().chunks(4096) {
            stream.take(piece);
        }
        let text = stream.finish().text;
        let took = began.elapsed();
        assert!(text.ends_with("build\n[secret ci#key]\nline-07999-of-another\n"));
        assert!(took < std::time::Duration::from_secs(3), "{took:?}");
    }

    /// The worker knows a step's line by these very words.
    #[test]
    fn the_line_of_a_steps_cut_is_as_the_worker_reads_it() {
        let text = captured(&[b'x'; 100], 7, &keep(10, 10, &[]));
        let (first, last) = ("x".repeat(10), "x".repeat(10));
        assert_eq!(
            text,
            format!("{first}\n[80 bytes left out here. AEGIS keeps the beginning and the end of a step's output and no copy of the rest; to keep all of it, write it to a file and keep that as an artifact.]\n{last}")
        );
    }

    /// All of a text is kept, and nothing of a value or of one of its lines.
    #[test]
    fn a_text_without_its_secrets_is_whole() {
        let secrets = keep(0, 0, &[("ci#key", "abcdef\nghijkl")]).secrets;
        let hidden = HiddenValues::new(&secrets);
        let long = "─".repeat(200_000);
        let text = hidden.taken_out_of(&format!("ghijkl{long}abcdef\nghijkl"));
        assert_eq!(text, format!("[secret ci#key]{long}[secret ci#key]"));
        // Each text is one of its own: what one ends with begins no value in
        // the next.
        for (text, left) in [
            ("", ""),
            ("an abc", "an abc"),
            ("def", "def"),
            ("ghijkl", "[secret ci#key]"),
        ] {
            assert_eq!(hidden.taken_out_of(text), left);
        }
        let none = HiddenValues::new(&HashMap::new());
        assert_eq!(none.taken_out_of("ghijkl"), "ghijkl");
    }

    /// An output cut twice still says how much of the first is missing,
    /// wherever the first cut's line stands to the second's.
    #[test]
    fn an_output_cut_again_names_all_that_is_missing() {
        let output = format!("it began\n{}\n97 passed\n", "é".repeat(5000));
        let once = captured(output.as_bytes(), 4096, &keep(1000, 3000, &[]));
        for first in [0, 1, 10, 500, 999, 1000, 1001, 1100, 1300, 2000] {
            for last in [0, 1, 11, 500, 2999, 3000, 3001, 3100] {
                let twice = cut_again(&once, first, last);
                // Two, where the first cut's line is in what is kept.
                let lines = left_out_lines(&twice);
                let begin = &twice[..lines[0].0.start];
                let end = &twice[lines[lines.len() - 1].0.end..];
                assert!(output.starts_with(begin), "{first} and {last}");
                assert!(output.ends_with(end), "{first} and {last}");
                let named: usize = lines.iter().map(|(_, bytes)| *bytes as usize).sum();
                let theirs: usize = lines.iter().map(|(line, _)| line.len()).sum();
                assert_eq!(
                    twice.len() - theirs + named,
                    output.len(),
                    "{first} and {last}"
                );
            }
        }
        assert_eq!(cut_again("all of it\n", 4, 6), "all of it\n");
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
