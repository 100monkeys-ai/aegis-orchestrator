// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! How long a rendered text may be, and how often its blocks are filled in.

use super::{
    render, render_until, MissingKey, NotRendered, MAX_COPIED_BYTES, MAX_FILLED_BLOCKS,
    MAX_PATH_BYTES, MAX_TEXT_BYTES,
};
use serde_json::json;
use std::time::Instant;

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

/// Each round of a loop is handed the keys on the way to its value.
#[test]
fn a_long_path_is_not_looped_over() {
    let data = |keys: usize| {
        (0..keys).fold(
            json!(1),
            |within, _| json!({ "k".repeat(MAX_COPIED_BYTES): within }),
        )
    };
    let most = MAX_PATH_BYTES / MAX_COPIED_BYTES;
    let template = "{{#each this}}{{@index}}{{/each}}";
    assert_eq!(
        render(template, &data(most), MissingKey::Fails).unwrap(),
        "0"
    );
    let sentence = refused(template, &data(most + 1));
    assert!(sentence.contains("together"), "{sentence}");
    // Many keys side by side are no long path.
    let side_by_side: serde_json::Map<_, _> = (0..100)
        .map(|n| (format!("{n:0>1000}"), json!(n)))
        .collect();
    assert!(render(template, &side_by_side, MissingKey::Fails).is_ok());
    // Without a block nothing is looped over.
    assert!(render("{{len this}}", &data(most + 1), MissingKey::Fails).is_ok());
}

#[test]
fn two_values_are_compared_as_handlebars_does() {
    let data = json!({ "a": [1, { "b": 2 }], "same": [1, { "b": 2 }], "text": "x", "one": 1 });
    for (template, text) in [
        ("{{eq a same}} {{ne a same}}", "true false"),
        ("{{eq a text}} {{ne a text}}", "false true"),
        ("{{eq one 1}} {{eq one \"1\"}}", "true false"),
        ("{{#if (eq text \"x\")}}y{{else}}n{{/if}}", "y"),
        ("{{#if (ne text \"x\")}}y{{else}}n{{/if}}", "n"),
        ("{{#eq text \"x\"}}y{{else}}n{{/eq}}", "y"),
        ("{{#ne text \"x\"}}y{{else}}n{{/ne}}", "n"),
        ("{{#ne text \"x\"}}y{{/ne}}", ""),
        ("{{#gt one 0}}y{{else}}n{{/gt}}", "y"),
        ("{{#lte one 0}}y{{else}}n{{/lte}}", "n"),
        ("{{#if (lt one \"2\")}}y{{else}}n{{/if}}", "y"),
    ] {
        assert_eq!(
            render(template, &data, MissingKey::Fails).unwrap(),
            text,
            "{template:?}"
        );
    }
    for template in ["{{eq text none}}", "{{ne none text}}", "{{eq text}}"] {
        assert!(
            matches!(
                render(template, &data, MissingKey::Fails),
                Err(NotRendered::Failed(_))
            ),
            "{template:?}"
        );
    }
    assert_eq!(
        render("{{eq text none}}", &data, MissingKey::IsBlank).unwrap(),
        "false"
    );
}

/// Every pair of these values, asked the package's own comparisons too.
#[test]
fn every_comparison_answers_as_handlebars_does() {
    let values = [
        json!(null),
        json!(true),
        json!(false),
        json!(0),
        json!(-1),
        json!(2),
        json!(2.0),
        json!(0.5),
        json!(-0.5),
        json!(9_007_199_254_740_992_u64),
        json!(9_007_199_254_740_993_u64),
        json!(9_007_199_254_740_992.0),
        json!(i64::MIN),
        json!(u64::MAX),
        json!(1e300),
        json!("2"),
        json!("2.0"),
        json!("-1"),
        json!("x"),
        json!(""),
        json!([1]),
        json!({ "b": 2 }),
    ];
    let template = ["eq", "ne", "gt", "gte", "lt", "lte"]
        .map(|name| format!("{{{{{name} one other}}}}"))
        .join(" ");
    let handlebars = handlebars::Handlebars::new();
    for one in &values {
        for other in &values {
            let data = json!({ "one": one, "other": other });
            assert_eq!(
                render(&template, &data, MissingKey::Fails).unwrap(),
                handlebars.render_template(&template, &data).unwrap(),
                "{data}"
            );
        }
    }
}

/// A comparison reads both values whole, so it looks at the clock as well.
#[test]
fn nothing_is_compared_when_the_time_is_over() {
    let data = json!({ "a": [1], "b": [1] });
    for template in [
        "{{eq a b}}",
        "{{ne a b}}",
        "{{gt a b}}",
        "{{gte a b}}",
        "{{lt a b}}",
        "{{#lte a b}}{{/lte}}",
        "{{len (eq a b)}}",
        "{{#eq a b}}{{/eq}}",
    ] {
        match render_until(template, &data, MissingKey::Fails, Instant::now()) {
            Err(NotRendered::Refused(sentence)) => {
                assert!(sentence.contains("5 seconds"), "{sentence}")
            }
            other => panic!("{template:?} gave {other:?}"),
        }
    }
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
