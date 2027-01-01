// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a stored trajectory is filed under (ADR-049 section 2)
//!
//! A trajectory is found again by the kind of task it solved. That kind is
//! given by the words of the task that stand in the list below, each once and
//! in alphabetical order: "Fix the failing tests" is `fail fix test`. Every
//! word of a signature comes from the list and none from the task itself, so
//! tasks of one kind meet whatever names and values each of them holds.
//!
//! Whoever looks for a trajectory makes the signature of the new task with the
//! same function.

use std::collections::{BTreeSet, HashSet};
use std::sync::LazyLock;

/// The words that tell one kind of task from another, in their base form. A
/// word that is also a common name of a person or a company stays out.
const WORDS: &str = "
    add adjust aggregate align analyse analyze answer append apply approve archive assemble assess
    assign attach audit automate backup benchmark book build bundle calculate cancel capture
    categorize change chart check choose classify clean clone close collect combine commit compare
    compile compose compress compute configure confirm connect convert copy correct count crawl
    create crop debug decode decrypt deduplicate define delete deploy describe design detect
    diagnose diff disable document download draft edit email enable encode encrypt enrich estimate
    evaluate execute explain explore export extend extract fail fetch fill filter find fix forecast
    format forward generate group guess handle highlight identify implement import improve index
    insert inspect install integrate investigate label launch lint list load lock log mail manage
    map measure merge migrate minify mock modify monitor move notify open optimise optimize order
    organise organize package parse patch pause plan plot post predict prepare print process
    profile proofread publish pull push query rank read rebase rebuild recommend record redact
    refactor refresh register release remove rename render repair replace reply report request
    research resize resolve restart restore resume retry review rewrite rotate run sample save scan
    schedule score scrape search select send serve setup share shorten simplify simulate solve sort
    split start stop store stream style submit summarise summarize sync tag test train transcribe
    transform translate trim triage troubleshoot tune uninstall unlock update upgrade upload
    validate verify visualise visualize watch write

    account agent algorithm alert api app application appointment archive article asset attachment
    audio authentication authorization backend balance banner benchmark binary blog bot branch
    browser budget bug button cache calendar campaign certificate changelog chapter chat checklist
    class cli cluster code column command comment component config configuration contact container
    content contract cost course crash cron csv customer dashboard data database dataset date
    deadline dependency deployment diagram dictionary directory documentation domain endpoint error
    essay event exception expense feature feed field file folder form frontend function game graph
    greeting guide header heading html icon image inbox incident input inventory invoice issue job
    json key keyword kernel language latency layout lead letter library licence license line link
    login logo loop lesson market meeting memory menu message metric migration model module music
    network news newsletter notebook note number offer output outline page paper paragraph password
    payment pdf performance permission photo picture pipeline podcast policy poem port presentation
    price product program project prompt proposal prototype quiz quote receipt recipe regression
    reminder repository response resume risk role route rule salary sale scene schema screenshot
    script section security sentence server service session sheet shell site slide snippet socket
    song spec specification speech spreadsheet story subscription subtitle summary support survey
    svg table task tax team template text theme thread ticket timeline timeout title token tool
    topic traffic transaction translation travel trend tutorial type typo user video vulnerability
    warning weather web webhook website widget word worker workflow xml yaml zip

    android ansible aws azure bash c css django docker dockerfile excel fastapi flask gcp git go
    golang gradle graphql helm ios java javascript jest jupyter kotlin kubernetes latex linux macos
    markdown maven mysql nginx node npm numpy pandas php playwright podman postgres postgresql
    powershell pytest python pytorch react redis regex rest ruby rust selenium sql sqlite svelte
    swift tailwind tensorflow terraform typescript vue webassembly windows wordpress

    arabic chinese dutch english french german hindi italian japanese korean polish portuguese
    russian spanish turkish ukrainian
";

static KNOWN: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| WORDS.split_whitespace().collect());

/// An ending, and what stands in its place in the base form.
const ENDINGS: [(&str, &str); 8] = [
    ("ies", "y"),
    ("ied", "y"),
    ("s", ""),
    ("es", ""),
    ("ed", ""),
    ("ed", "e"),
    ("ing", ""),
    ("ing", "e"),
];

/// The signature of a task that holds no known word.
const OTHER: &str = "other";

/// What a trajectory of `task` is filed under.
pub fn task_signature(task: &str) -> String {
    let words: BTreeSet<&'static str> = task.split_whitespace().filter_map(known_word).collect();
    if words.is_empty() {
        return OTHER.to_string();
    }
    words.into_iter().collect::<Vec<_>>().join(" ")
}

/// The word of the list that `token` is a form of. A token with anything but
/// letters inside it, such as a path or an address, is no word.
fn known_word(token: &str) -> Option<&'static str> {
    let token = token.trim_matches(|c: char| !c.is_alphanumeric());
    if token.len() > 32 || !token.chars().all(char::is_alphabetic) {
        return None;
    }
    let word = token.to_lowercase();
    let known = |base: &str| KNOWN.get(base).copied();
    known(&word).or_else(|| {
        ENDINGS.iter().find_map(|(ending, instead)| {
            let stem = word.strip_suffix(ending)?;
            known(&format!("{stem}{instead}")).or_else(|| known(undoubled(stem)?))
        })
    })
}

/// `stem` without its last letter when that letter stands there twice, as in
/// `runn` of "running".
fn undoubled(stem: &str) -> Option<&str> {
    let last = stem.chars().last()?;
    let shorter = stem.strip_suffix(last)?;
    shorter.ends_with(last).then_some(shorter)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signature_holds_known_words_alone_once_and_in_order() {
        for (task, signature) in [
            ("Write a file", "file write"),
            ("write, WRITE and (write) files!", "file write"),
            ("Running and stopped queries", "query run stop"),
            ("Deploying Quillon's website for Ada", "deploy website"),
            ("read /srv/report/file.csv", "read"),
            ("mail test@report.example", "mail"),
            ("Quillon 48213", OTHER),
            ("", OTHER),
        ] {
            assert_eq!(task_signature(task), signature, "{task}");
        }
    }

    #[test]
    fn a_signature_is_its_own_signature() {
        let once = task_signature("Summarize the failing Python tests and email a report");
        assert_eq!(once, "email fail python report summarize test");
        assert_eq!(task_signature(&once), once);
    }
}
