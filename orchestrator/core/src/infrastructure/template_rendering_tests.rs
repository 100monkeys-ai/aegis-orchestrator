// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! How long a rendered text may be, and how often its blocks are filled in.

use super::{render, MissingKey, NotRendered, MAX_COPIED_BYTES, MAX_FILLED_BLOCKS, MAX_TEXT_BYTES};
use serde_json::json;

fn refused(template: &str, data: &serde_json::Value) -> String {
    match render(template, data, MissingKey::Fails) {
        Err(NotRendered::Refused(sentence)) => sentence,
        other => panic!("{:?} is no refusal", other.map(|text| text.len())),
    }
}

/// What a template says is untouched by the counting.
#[test]
fn an_ordinary_template_renders_as_written() {
    let data = json!({ "a": [1, 2, 3], "none": [], "yes": true, "text": "`\"<&" });
    for (template, text) in [
        ("{{#each a}}{{this}},{{/each}}", "1,2,3,"),
        (
            "{{#each a}}\n- {{this}}\n{{/each}}\nend",
            "- 1\n- 2\n- 3\nend",
        ),
        ("{{#each none}}x{{else}}empty{{/each}}", "empty"),
        ("{{#if no}}1{{else if yes}}2{{else}}3{{/if}}", "2"),
        ("{{#each a}}{{#if @last}}{{this}}{{/if}}{{/each}}", "3"),
        ("{{text}} {{len a}}", "`\"<& 3"),
    ] {
        assert_eq!(
            render(template, &data, MissingKey::Fails).unwrap(),
            text,
            "{template:?}"
        );
    }
}

#[test]
fn a_missing_key_fails_or_is_blank_as_asked() {
    let data = json!({});
    assert!(matches!(
        render("{{missing}}", &data, MissingKey::Fails),
        Err(NotRendered::Failed(_))
    ));
    assert_eq!(
        render("{{missing}}", &data, MissingKey::IsBlank).unwrap(),
        ""
    );
}

#[test]
fn a_text_over_the_limit_is_refused() {
    let data = json!({ "part": "x".repeat(MAX_TEXT_BYTES / 4) });
    let whole = render(&"{{part}}".repeat(4), &data, MissingKey::Fails).unwrap();
    assert_eq!(whole.len(), MAX_TEXT_BYTES);
    let sentence = refused(&("{{part}}".repeat(4) + "."), &data);
    assert!(sentence.contains("8 MiB"), "{sentence}");
}

/// Blocks inside each other multiply, and count although they write nothing.
#[test]
fn blocks_filled_in_too_often_are_refused() {
    let data = json!({ "a": vec![0; 1000] });
    assert!(render("{{#each a}}{{/each}}", &data, MissingKey::Fails).is_ok());
    let sentence = refused("{{#each a}}{{#each @root.a}}{{/each}}{{/each}}", &data);
    assert!(
        sentence.contains(&MAX_FILLED_BLOCKS.to_string()),
        "{sentence}"
    );
}

/// Its shape is checked here too, so no caller can leave that out.
#[test]
fn a_template_with_parts_is_refused() {
    let sentence = refused(
        "{{#*inline \"note\"}}a note{{/inline}}{{> note}}",
        &json!({}),
    );
    assert!(sentence.contains("parts"), "{sentence}");
}

/// `(lookup …)` hands a tag a copy, so it gives small values only; a value
/// looked up to be written, or named, is as large as it likes.
#[test]
fn a_lookup_in_brackets_gives_small_values_only() {
    let data = json!({
        "text": "x".repeat(MAX_COPIED_BYTES),
        "long": "x".repeat(MAX_COPIED_BYTES + 1),
        "list": [1, 2],
        "names": ["text", "long"],
    });
    let rendered = |template: &str| render(template, &data, MissingKey::Fails);
    assert_eq!(rendered("{{len (lookup this \"text\")}}").unwrap(), "1024");
    assert_eq!(rendered("{{#if (lookup list 0)}}y{{/if}}").unwrap(), "y");
    assert_eq!(
        rendered("{{lookup names 0}} {{lookup list 1}}").unwrap(),
        "text 2"
    );
    assert_eq!(rendered("{{lookup this \"long\"}}").unwrap().len(), 1025);
    assert_eq!(rendered("{{len long}} {{len list}}").unwrap(), "1025 2");
    for template in [
        "{{len (lookup this \"long\")}}",
        "{{#each (lookup this \"list\")}}{{this}}{{/each}}",
    ] {
        let sentence = refused(template, &data);
        assert!(sentence.contains("(lookup"), "{sentence}");
    }
    assert!(matches!(
        rendered("{{lookup this \"none\"}}"),
        Err(NotRendered::Failed(_))
    ));
}

/// A loop hands each round its key.
#[test]
fn a_long_key_is_not_looped_over() {
    let data = |length: usize| json!({ "a": { "k".repeat(length): 1 } });
    let template = "{{#each a}}{{len @key}}{{/each}}";
    let text = render(template, &data(MAX_COPIED_BYTES), MissingKey::Fails).unwrap();
    assert_eq!(text, "1024");
    let sentence = refused(template, &data(MAX_COPIED_BYTES + 1));
    assert!(sentence.contains("key"), "{sentence}");
    // Without a block nothing is looped over.
    assert!(render("{{len a}}", &data(MAX_COPIED_BYTES + 1), MissingKey::Fails).is_ok());
}

/// A template writes to its text only.
#[test]
fn a_template_writes_no_log() {
    assert!(matches!(
        render("{{log \"x\"}}", &json!({}), MissingKey::Fails),
        Err(NotRendered::Failed(_))
    ));
}

/// The deepest template that is taken renders on a thread with the stack the
/// server's threads have (2 MiB, tokio's own).
#[test]
fn the_deepest_template_fits_a_servers_thread() {
    use crate::domain::template_shape::{MAX_BLOCKS_WITHIN, MAX_CALLS_WITHIN};
    let call = "{{len ".to_string()
        + &"(len ".repeat(MAX_CALLS_WITHIN)
        + "a"
        + &")".repeat(MAX_CALLS_WITHIN)
        + "}}";
    let template =
        "{{#if a}}".repeat(MAX_BLOCKS_WITHIN) + &call + &"{{/if}}".repeat(MAX_BLOCKS_WITHIN);
    let text = std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(move || render(&template, &json!({ "a": "x" }), MissingKey::Fails).unwrap())
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(text, "0");
}
