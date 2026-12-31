// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The parts and the depth of a template
//!
//! A manifest's author writes templates that the orchestrator renders: an
//! agent's prompt, `done_when`, an output handler's text. [`refusal`] holds
//! one to a shape before the template engine reads it: a template stands
//! alone, so it neither defines nor includes parts, and its blocks and calls
//! stand inside each other only so far.
//!
//! It reads the text once, front to back, as the engine's grammar does
//! (`handlebars` 6.4.0, `grammar.pest`): where a tag starts and ends, what is
//! a quoted text, a comment or written out after a backslash. What it cannot
//! tell apart as simply, a list or an object written out in a tag and a raw
//! block, it refuses. A tag that never ends it leaves to the engine, whose
//! own refusal names the line.

/// How long a template may be, in bytes: 256 KiB.
pub const MAX_TEMPLATE_BYTES: usize = 256 * 1024;

/// The most that a template's tags times its bytes may be: the longest template
/// may have 381 tags, and one of 16 KiB as many as fit in it.
pub const MAX_TAGS_BY_BYTES: usize = 100_000_000;

/// How many backslashes may stand in a row.
pub const MAX_BACKSLASHES: usize = 256;

/// How many blocks (`{{#if}}`, `{{#each}}`) may stand inside each other; each
/// `{{else if}}` counts as one more.
pub const MAX_BLOCKS_WITHIN: usize = 32;

/// How many calls (`(len x)`) may stand inside each other in one tag.
pub const MAX_CALLS_WITHIN: usize = 16;

/// How many words one tag may have, its name and those in brackets counted:
/// a tag holds the value of each until it is done.
pub const MAX_WORDS_IN_A_TAG: usize = 64;

/// How long a quoted text in a tag may be, in bytes: 1 KiB.
pub const MAX_QUOTED_BYTES: usize = 1024;

/// Why `template` is not taken, as a sentence for its author; `None` for one
/// that is.
pub fn refusal(template: &str) -> Option<String> {
    if template.len() > MAX_TEMPLATE_BYTES {
        return Some(format!(
            "the template is longer than {} KiB",
            MAX_TEMPLATE_BYTES / 1024
        ));
    }
    // One written out after a backslash or within a comment counts as well.
    let most_tags = MAX_TAGS_BY_BYTES / template.len().max(1);
    if template.matches("{{").count() > most_tags {
        return Some(format!(
            "the template has more than {most_tags} tags, the most for one of {} KiB; shorten it, \
             or use fewer tags",
            template.len().div_ceil(1024)
        ));
    }
    let text = template.as_bytes();
    // The levels each open block takes, and their sum.
    let mut open: Vec<usize> = Vec::new();
    let mut depth = 0;
    let mut at = 0;
    while at < text.len() {
        if text[at] == b'\\' {
            let run = text[at..].iter().take_while(|b| **b == b'\\').count();
            if run > MAX_BACKSLASHES {
                return Some(format!(
                    "the template has more than {MAX_BACKSLASHES} backslashes in a row"
                ));
            }
            at += run;
            // One backslash writes the tag after it out; more stand for
            // themselves.
            if run == 1 && text[at..].starts_with(b"{{") {
                at += 2;
                if text[at..].starts_with(b"{{") {
                    at += 2;
                }
            }
            continue;
        }
        if !text[at..].starts_with(b"{{") {
            at += 1;
            continue;
        }
        if text[at..].starts_with(b"{{{{") {
            return Some(
                "the template has a raw block ({{{{ }}}}); write its text out".to_string(),
            );
        }
        if text[at..].starts_with(b"{{!") {
            let dashes = skip(text, at + 3, b" \t\r\n");
            at = if text[dashes..].starts_with(b"--") {
                // Such a comment may hold tags, so it ends as it opens.
                match find(text, dashes + 2, b"--}}") {
                    Some(end) => end + 4,
                    None => return Some(open_comment()),
                }
            } else {
                find(text, at + 3, b"}}")? + 2
            };
            continue;
        }

        at = skip(text, at + 2, b" \t\r\n~");
        match text.get(at) {
            Some(b'>' | b'*') => return Some(parts()),
            Some(b'{') => at += 1,
            Some(b'#') => {
                at = skip(text, at + 1, b" \t\r\n");
                if matches!(text.get(at), Some(b'>' | b'*')) {
                    return Some(parts());
                }
                open.push(1);
                depth += 1;
            }
            Some(b'/') => depth -= open.pop().unwrap_or(0),
            _ => {
                let alternative = if text[at..].starts_with(b"else") {
                    4
                } else if text[at..].starts_with(b"^") {
                    1
                } else {
                    0
                };
                at += alternative;
                let bare = text[skip(text, at, b" \t\r\n~")..].starts_with(b"}}");
                if let (true, false, Some(block)) = (alternative > 0, bare, open.last_mut()) {
                    *block += 1;
                    depth += 1;
                }
            }
        }
        if depth > MAX_BLOCKS_WITHIN {
            return Some(format!(
                "the template has more than {MAX_BLOCKS_WITHIN} blocks inside each other"
            ));
        }
        match after_tag(text, at) {
            Tag::Ends(end) => at = end,
            Tag::NeverEnds => return None,
            Tag::Refused(refusal) => return Some(refusal),
        }
    }
    None
}

enum Tag {
    Ends(usize),
    NeverEnds,
    Refused(String),
}

/// The rest of the tag whose name or first argument stands at `at`.
fn after_tag(text: &[u8], mut at: usize) -> Tag {
    let mut calls = 0_usize;
    let mut words = 0_usize;
    // Whether what stands at `at` begins a word. The grammar needs no space
    // between two words, so whatever may begin one counts as one.
    let mut apart = true;
    while let Some(byte) = text.get(at) {
        let after_a_separator = at > 0 && matches!(text[at - 1], b'.' | b'/');
        words += match byte {
            b'"' | b'\'' | b'[' | b'@' => 1,
            b'.' | b'/' if after_a_separator => 1,
            b'}' | b')' | b'(' | b'=' | b'|' | b'~' | b'&' => 0,
            byte if byte.is_ascii_whitespace() => 0,
            _ => usize::from(apart),
        };
        apart = matches!(
            byte,
            b'"' | b'\'' | b'[' | b')' | b'(' | b'=' | b'|' | b'~' | b'&'
        ) || byte.is_ascii_whitespace();
        if words > MAX_WORDS_IN_A_TAG {
            return Tag::Refused(format!(
                "the template has a tag of more than {MAX_WORDS_IN_A_TAG} words"
            ));
        }
        match byte {
            b'}' if text[at..].starts_with(b"}}") => return Tag::Ends(at + 2),
            b'"' | b'\'' => match after_quoted(text, at) {
                // Its two quotes are not counted.
                Some(end) if end - at - 2 > MAX_QUOTED_BYTES => {
                    return Tag::Refused(format!(
                        "the template has a quoted text of more than {MAX_QUOTED_BYTES} bytes in a \
                         tag; write it outside, or give it as input"
                    ))
                }
                Some(end) => at = end,
                None => return Tag::NeverEnds,
            },
            b'[' => {
                let rest = &text[at + 1..];
                let end = rest.iter().position(|b| *b == b']');
                let within = &rest[..end.unwrap_or(rest.len())];
                if within
                    .iter()
                    .any(|b| matches!(b, b'[' | b'{' | b'"' | b'\''))
                {
                    return Tag::Refused(written_out());
                }
                match end {
                    Some(end) => at += end + 2,
                    None => return Tag::NeverEnds,
                }
            }
            b'{' => return Tag::Refused(written_out()),
            b'(' => {
                calls += 1;
                if calls > MAX_CALLS_WITHIN {
                    return Tag::Refused(format!(
                        "the template has more than {MAX_CALLS_WITHIN} calls inside each other"
                    ));
                }
                at += 1;
            }
            b')' => {
                calls = calls.saturating_sub(1);
                at += 1;
            }
            _ => at += 1,
        }
    }
    Tag::NeverEnds
}

/// The first place from `at` on that holds none of `skipped`.
fn skip(text: &[u8], at: usize, skipped: &[u8]) -> usize {
    text[at..]
        .iter()
        .position(|b| !skipped.contains(b))
        .map_or(text.len(), |n| at + n)
}

/// Past the quoted text that opens at `at`; `None` when it never closes.
fn after_quoted(text: &[u8], at: usize) -> Option<usize> {
    let quote = text[at];
    let mut at = at + 1;
    while let Some(byte) = text.get(at) {
        match byte {
            b'\\' => at += 2,
            byte if *byte == quote => return Some(at + 1),
            _ => at += 1,
        }
    }
    None
}

fn find(text: &[u8], from: usize, what: &[u8]) -> Option<usize> {
    text[from..]
        .windows(what.len())
        .position(|window| window == what)
        .map(|n| from + n)
}

fn parts() -> String {
    "the template defines or includes parts ({{> }}, {{#* }}); a template stands alone, so write \
     the part's text where it is used"
        .to_string()
}

fn open_comment() -> String {
    "the template has a comment that opens with {{!-- and does not end with --}}".to_string()
}

fn written_out() -> String {
    "the template writes a list or an object out in a tag; give it as input and name it".to_string()
}

#[cfg(test)]
#[path = "template_shape_tests.rs"]
mod tests;
