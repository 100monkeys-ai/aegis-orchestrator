// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! How much of what its hosts said one tool answer carries.
//!
//! A host sends at most a few hundred KiB of each stream, and a fleet has any
//! number of hosts. The answer is read as a whole, by an agent or into a run's
//! record, so its hosts share a bound. It holds whatever a host sends: its
//! daemon may be another than ours.

use crate::domain::step_output::{cut_again, HiddenValues};
use crate::domain::workspace_secrets::{
    fit_one_command, SecretRef, SecretsTooLarge, EDGE_STEP_SECRETS_ARG,
};
use serde_json::Value;

/// The most bytes of output in one answer, of all its hosts together.
const ANSWER_MOST: usize = 512 * 1024;
/// The most bytes of one stream of one host.
const STREAM_MOST: usize = 64 * 1024;
/// What each stream has room for however many hosts there are: enough to see
/// how the command ended.
const STREAM_LEAST: usize = 1024;
/// The most bytes of what a host says of its failure.
const ERROR_MOST: usize = 4 * 1024;

/// How the answer to one call tells what its hosts sent.
pub(crate) struct AnsweredOutput {
    hosts: usize,
    is_command: bool,
    /// The values the call carried. The host takes them out of what it sends;
    /// they are taken out here too, and before a cut, which could leave a part
    /// of one that is then not found any more.
    secrets: HiddenValues,
}

impl AnsweredOutput {
    /// For a call of `tool` with `args` on `hosts` hosts. One whose secrets no
    /// host would be sent is refused.
    pub(crate) fn new(tool: &str, args: &Value, hosts: usize) -> Result<Self, SecretsTooLarge> {
        let is_command = tool == "cmd.run";
        let sent = args.get(EDGE_STEP_SECRETS_ARG).and_then(Value::as_object);
        let sent = sent.filter(|_| is_command).into_iter().flatten();
        let sent = sent.filter_map(|(name, value)| Some((name, value.as_str()?)));
        fit_one_command(sent.clone().map(|(_, value)| value))?;
        let secrets = sent
            .filter_map(|(name, value)| Some((SecretRef::parse(name)?, value.to_string())))
            .collect();
        Ok(Self {
            hosts,
            is_command,
            secrets: HiddenValues::new(&secrets),
        })
    }

    /// Whether an answer may have a structured result. It is told as JSON on
    /// stdout too and is read as a whole, so it is not cut: its own tool
    /// bounds it. A command has none, whatever its host sends.
    pub(crate) fn may_be_structured(&self) -> bool {
        !self.is_command
    }

    /// A stream of one host.
    pub(crate) fn stream(&self, text: &str) -> String {
        share_of(&self.secrets.taken_out_of(text), self.hosts)
    }

    /// What a host says of its failure.
    pub(crate) fn error(&self, text: &str) -> String {
        let mut text = self.secrets.taken_out_of(text);
        if text.len() > ERROR_MOST {
            text.truncate(text.floor_char_boundary(ERROR_MOST));
            text.push_str(" [...]");
        }
        text
    }
}

/// `text`, a stream of one of `hosts` hosts, as their answer carries it: whole
/// where it fits, else its beginning and, as that says how a command ended,
/// three times as much of its end.
fn share_of(text: &str, hosts: usize) -> String {
    let most = (ANSWER_MOST / (2 * hosts.max(1))).clamp(STREAM_LEAST, STREAM_MOST);
    let first = most / 4;
    cut_again(text, first, most - first)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// More than the line that says what is missing.
    const LINE: usize = 256;

    #[test]
    fn the_hosts_of_an_answer_share_its_bound() {
        let long = "x".repeat(256 * 1024);
        for (hosts, most) in [
            (0, STREAM_MOST),
            (1, STREAM_MOST),
            (4, STREAM_MOST),
            (8, ANSWER_MOST / 16),
            (100, ANSWER_MOST / 200),
            (100_000, STREAM_LEAST),
        ] {
            let share = share_of(&long, hosts);
            assert!(
                share.len() > most && share.len() < most + LINE,
                "{hosts} hosts: {} bytes",
                share.len()
            );
        }
    }

    #[test]
    fn a_short_output_is_answered_whole() {
        assert_eq!(share_of("a warning\n", 100_000), "a warning\n");
    }

    #[test]
    fn a_short_error_is_told_whole_and_a_long_one_is_cut_between_characters() {
        let told = AnsweredOutput::new("host.apply", &serde_json::json!({}), 1).unwrap();
        assert_eq!(told.error("no such unit"), "no such unit");
        let long = told.error(&"─".repeat(ERROR_MOST));
        assert_eq!(long, format!("{} [...]", "─".repeat(ERROR_MOST / 3)));
    }
}
