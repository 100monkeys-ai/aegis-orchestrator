// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a template's parts and depth may be.

use super::{
    refusal, MAX_BACKSLASHES, MAX_BLOCKS_WITHIN, MAX_CALLS_WITHIN, MAX_QUOTED_BYTES,
    MAX_TAGS_BY_BYTES, MAX_TEMPLATE_BYTES, MAX_WORDS_IN_A_TAG,
};

/// Words are counted however they are set apart.
#[test]
fn a_tag_has_only_so_many_words() {
    for word in [
        " a", " (len a)", "\"a\"", "[a]", "@a", " ../a", "../a", " k=1",
    ] {
        let tag = |n: usize| "{{and a".to_string() + &word.repeat(n) + "}}";
        assert_eq!(refusal(&tag(4)), None, "{word:?}");
        let refused = refusal(&tag(MAX_WORDS_IN_A_TAG)).expect(word);
        assert!(
            refused.contains(&MAX_WORDS_IN_A_TAG.to_string()),
            "{refused}"
        );
    }
    let most = "{{and".to_string() + &" a".repeat(MAX_WORDS_IN_A_TAG - 1) + "}}";
    assert_eq!(refusal(&most.repeat(3)), None);
}

#[test]
fn a_quoted_text_in_a_tag_is_short() {
    let tag = |n: usize| "{{len \"".to_string() + &"x".repeat(n) + "\"}}";
    assert_eq!(refusal(&tag(MAX_QUOTED_BYTES)), None);
    let refused = refusal(&tag(MAX_QUOTED_BYTES + 1)).expect("one byte too long");
    assert!(refused.contains("quoted"), "{refused}");
}

#[test]
fn a_template_is_only_so_long() {
    assert_eq!(refusal(&"x".repeat(MAX_TEMPLATE_BYTES)), None);
    let refused = refusal(&"x".repeat(MAX_TEMPLATE_BYTES + 1)).expect("one byte too long");
    assert!(refused.contains("256 KiB"), "{refused}");
}

#[test]
fn a_long_template_has_fewer_tags_than_a_short_one() {
    let longest = |tags: usize| "{{a}}".repeat(tags) + &"x".repeat(MAX_TEMPLATE_BYTES - 5 * tags);
    let most = MAX_TAGS_BY_BYTES / MAX_TEMPLATE_BYTES;
    assert_eq!(refusal(&longest(most)), None);
    let refused = refusal(&longest(most + 1)).expect("one tag too many");
    assert!(refused.contains(&format!("{most} tags")), "{refused}");
    assert_eq!(refusal(&"{{a}}".repeat(4 * most)), None);
}

#[test]
fn only_so_many_backslashes_stand_in_a_row() {
    let row = |n: usize| "a ".to_string() + &"\\".repeat(n) + " b";
    assert_eq!(refusal(&row(MAX_BACKSLASHES).repeat(3)), None);
    let refused = refusal(&row(MAX_BACKSLASHES + 1)).expect("one backslash too many");
    assert!(refused.contains("backslashes"), "{refused}");
}

#[test]
fn an_ordinary_template_is_taken() {
    for template in [
        "",
        "Task: {{instruction}}\nUser: {{input}}",
        "{{#if intent}}\n\nTask: {{intent}}{{/if}}",
        "{{#if a}}1{{else if b}}2{{else}}3{{/if}}",
        "{{#each items as |item|}}- {{item.name}}\n{{/each}}",
        "{{{raw}}} {{&plain}} {{~trimmed~}}",
        "{{#if (eq kind \"x\")}}{{len list}}{{/if}}",
        "{{context.[a key]}} {{lookup rows [0]}}",
        "{{!-- {{> named in a comment}} --}}{{x}}",
        "{{say \"{{> named in a text}}\"}}",
        "written out: \\{{> name}}, then {{x}}",
        "[[[[ ((( {\"a\": {\"b\": 1}} \" ' {{x}} ]] )",
    ] {
        assert_eq!(refusal(template), None, "{template:?}");
    }
}

#[test]
fn a_template_with_parts_is_refused() {
    for template in [
        "{{> name}}",
        "{{>name}}",
        "{{~ > name}}",
        "{{#> name}}x{{/name}}",
        "{{#*inline \"name\"}}x{{/inline}}",
        "{{# *inline \"name\"}}x{{/inline}}",
        "{{* name}}",
        "{{#if a}}{{> name}}{{/if}}",
        // Two backslashes are written out, and the tag after them is one.
        "\\\\{{> name}}",
        "{{!-- a comment --}}{{> name}}",
    ] {
        let refused = refusal(template).unwrap_or_else(|| panic!("{template:?} was taken"));
        assert!(refused.contains("parts"), "{template:?}: {refused}");
    }
}

#[test]
fn blocks_within_blocks_are_counted_and_blocks_side_by_side_are_not() {
    let nested = |n: usize| "{{#if a}}".repeat(n) + "x" + &"{{/if}}".repeat(n);
    assert_eq!(refusal(&nested(MAX_BLOCKS_WITHIN)), None);
    let refused = refusal(&nested(MAX_BLOCKS_WITHIN + 1)).expect("one block too deep");
    assert!(
        refused.contains(&MAX_BLOCKS_WITHIN.to_string()),
        "{refused}"
    );

    assert_eq!(refusal(&"{{#if a}}x{{/if}}".repeat(500)), None);

    // Each further condition of one block stands inside the one before it.
    let chained =
        |n: usize| "{{#if a}}1".to_string() + &"{{else if b}}2".repeat(n) + "{{else}}3{{/if}}";
    assert_eq!(refusal(&chained(MAX_BLOCKS_WITHIN - 1)), None);
    assert!(refusal(&chained(MAX_BLOCKS_WITHIN)).is_some());
}

#[test]
fn calls_within_calls_are_counted() {
    let nested = |n: usize| "{{len ".to_string() + &"(len ".repeat(n) + "a" + &")".repeat(n) + "}}";
    assert_eq!(refusal(&nested(MAX_CALLS_WITHIN)), None);
    let refused = refusal(&nested(MAX_CALLS_WITHIN + 1)).expect("one call too deep");
    assert!(refused.contains(&MAX_CALLS_WITHIN.to_string()), "{refused}");
}

#[test]
fn a_list_or_an_object_written_out_in_a_tag_is_refused() {
    for template in [
        "{{#each [[1], [2]]}}x{{/each}}",
        "{{#each [\"a\", \"b\"]}}x{{/each}}",
        "{{show {\"a\": 1}}}",
        "{{show {}}}",
        "{{show [[",
    ] {
        let refused = refusal(template).unwrap_or_else(|| panic!("{template:?} was taken"));
        assert!(
            refused.contains("list or an object"),
            "{template:?}: {refused}"
        );
    }
}

#[test]
fn a_raw_block_is_refused() {
    let refused = refusal("{{{{raw}}}} {{x}} {{{{/raw}}}}").expect("a raw block");
    assert!(refused.contains("raw block"), "{refused}");
}

/// A tag that never ends is the template engine's to refuse, with its line.
#[test]
fn an_unfinished_tag_is_left_to_the_engine() {
    for template in ["{{x", "{{say \"x", "{{! x", "{{", "\\"] {
        assert_eq!(refusal(template), None, "{template:?}");
    }
}

/// The engine would look for its end again at every such comment.
#[test]
fn a_comment_ends_as_it_opens() {
    assert_eq!(refusal("{{!-- a }} b --}}{{! c }}{{!c}}"), None);
    let refused = refusal("{{!-- a }}").expect("a comment without its end");
    assert!(refused.contains("--}}"), "{refused}");
}
