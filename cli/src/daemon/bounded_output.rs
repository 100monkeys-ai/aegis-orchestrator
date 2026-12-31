// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What the daemon keeps of what a host state's programs and a spoke print.
//!
//! Every stream is read to its end, so that its program does not block, in
//! memory that does not grow with it. What is read as a whole, such as a list
//! or a report, is kept whole or not at all: a part of it would read as if it
//! were all. What a program says of its failure keeps its last lines.

use tokio::io::{AsyncRead, AsyncReadExt};

/// The most bytes of an output that is read as a whole. A message to core
/// holds no more.
const WHOLE_MOST: usize = 4 * 1024 * 1024;
/// The most bytes of the last lines that are kept.
const LAST_MOST: usize = 16 * 1024;
/// How much of a stream is read at once.
const READ_AT_ONCE: usize = 32 * 1024;

/// Give `take` each piece of `source` until it ends.
pub(super) async fn each_piece(
    source: Option<impl AsyncRead + Unpin>,
    mut take: impl FnMut(&[u8]),
) -> std::io::Result<()> {
    let Some(mut source) = source else {
        return Ok(());
    };
    let mut piece = vec![0; READ_AT_ONCE];
    loop {
        let read = source.read(&mut piece).await?;
        if read == 0 {
            return Ok(());
        }
        take(&piece[..read]);
    }
}

/// An output that is read as a whole.
#[derive(Default)]
pub(super) struct Whole {
    kept: Vec<u8>,
    too_much: bool,
}

impl Whole {
    pub(super) fn take(&mut self, piece: &[u8]) {
        if self.too_much || piece.len() > WHOLE_MOST - self.kept.len() {
            self.too_much = true;
            self.kept = Vec::new();
        } else {
            self.kept.extend_from_slice(piece);
        }
    }

    /// All that `who` printed, or a sentence that it was too much.
    pub(super) fn finish(self, who: &str) -> Result<Vec<u8>, String> {
        if self.too_much {
            return Err(format!(
                "{who} answered more than {} MiB, so none of it was read",
                WHOLE_MOST / (1024 * 1024)
            ));
        }
        Ok(self.kept)
    }
}

/// The last lines of an output, each of them whole.
#[derive(Default)]
pub(super) struct LastLines {
    kept: Vec<u8>,
    left_out: u64,
}

impl LastLines {
    pub(super) fn take(&mut self, piece: &[u8]) {
        self.kept.extend_from_slice(piece);
        // Not at every piece: each byte is moved once at most.
        if self.kept.len() > 2 * LAST_MOST {
            self.leave_out();
        }
    }

    fn leave_out(&mut self) {
        let from = self.kept.len().saturating_sub(LAST_MOST);
        self.left_out += from as u64;
        self.kept.drain(..from);
    }

    /// The output, or its last lines after one that says how much is missing.
    /// The rest of a line that was cut is left out too: whoever hides a value
    /// in these lines would not know a part of it.
    pub(super) fn finish(mut self) -> String {
        self.leave_out();
        if self.left_out == 0 {
            return String::from_utf8_lossy(&self.kept).into_owned();
        }
        let end = self.kept.iter().position(|byte| *byte == b'\n');
        let cut = end.map_or(self.kept.len(), |end| end + 1);
        let left_out = self.left_out + cut as u64;
        let last = String::from_utf8_lossy(&self.kept[cut..]);
        if last.trim().is_empty() {
            return format!("[{left_out} bytes left out here: the last line is too long to show]");
        }
        format!("[{left_out} bytes left out here]\n{last}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_output_is_kept_whole_or_not_at_all() {
        let mut fits = Whole::default();
        fits.take(&vec![b'x'; WHOLE_MOST - 1]);
        fits.take(b"y");
        assert_eq!(fits.finish("ufw").unwrap().len(), WHOLE_MOST);

        let mut over = Whole::default();
        over.take(&vec![b'x'; WHOLE_MOST]);
        // What comes after it is not taken for the whole either.
        for piece in ["y", "z"] {
            over.take(piece.as_bytes());
            assert_eq!(over.kept.capacity(), 0);
        }
        assert_eq!(
            over.finish("ufw").unwrap_err(),
            "ufw answered more than 4 MiB, so none of it was read"
        );
    }

    #[test]
    fn the_last_lines_are_whole_and_say_how_much_is_missing() {
        let line = "─ a line of output\n";
        let output = line.repeat(200_000);
        for size in [1000, 4096, 1 << 20] {
            let mut last = LastLines::default();
            for piece in output.as_bytes().chunks(size) {
                last.take(piece);
                assert!(last.kept.len() <= 2 * LAST_MOST);
            }
            let text = last.finish();
            let (said, lines) = text.split_once('\n').unwrap();
            assert!(lines.len() <= LAST_MOST && lines.len() > LAST_MOST - line.len());
            assert_eq!(lines, line.repeat(lines.len() / line.len()));
            let left_out = output.len() - lines.len();
            assert_eq!(said, format!("[{left_out} bytes left out here]"));
        }
    }

    #[test]
    fn a_short_output_is_kept_as_it_is() {
        let mut last = LastLines::default();
        last.take(b"one\n\ntw");
        last.take(b"o");
        assert_eq!(last.finish(), "one\n\ntwo");
    }

    #[test]
    fn no_part_of_a_line_that_was_cut_is_told() {
        for end in ["", "\n", "\n\n"] {
            let output = format!("{}{end}", "x".repeat(100_000));
            let mut last = LastLines::default();
            last.take(output.as_bytes());
            let text = last.finish();
            assert!(text.contains("too long to show"), "{text}");
            assert!(!text.contains("xx"), "{text}");
        }
    }
}
