// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A `file` resource of a deploy's HostState file may name its text in the
//! same tree, `content_from: <path>`, instead of holding a copy (AEGIS
//! ADR-157). The names are filled in before the manifest is validated, so
//! the registered version holds the full text and no `content_from`.

use super::str_field;
use serde_json::Value;
use std::collections::BTreeMap;

/// The longest text a `content_from` fills in: a card shows it whole.
pub const CONTENT_FROM_MAX_BYTES: usize = 256 * 1024;

fn resources_of(doc: &Value) -> impl Iterator<Item = &Value> {
    doc.pointer("/spec/resources")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

/// The paths the resources of `written`, the file `path` of a run's tree,
/// name with `content_from`, each once; or the sentence refusing one that
/// cannot be filled in. A file that is no YAML names none:
/// [`super::manifest_from_tree`] refuses it.
pub fn files_named(path: &str, written: &[u8]) -> Result<Vec<String>, String> {
    let Ok(doc) = serde_yaml::from_slice::<Value>(written) else {
        return Ok(Vec::new());
    };
    let mut named: Vec<String> = Vec::new();
    for r in resources_of(&doc) {
        let Some(from) = r.get("content_from") else {
            continue;
        };
        let id = str_field(r, "id").unwrap_or("with no id");
        let refused = |why: &str| Err(format!("'{path}' of the run's tree, resource {id}: {why}"));
        if str_field(r, "kind") != Some("file") {
            return refused("only a file takes content_from");
        }
        if r.get("content").is_some() {
            return refused("a file takes content or content_from, not both");
        }
        match from.as_str().filter(|from| !from.is_empty()) {
            Some(from) if named.iter().any(|n| n == from) => {}
            Some(from) => named.push(from.to_string()),
            None => return refused("content_from must be a path of the same tree"),
        }
    }
    Ok(named)
}

/// `bytes`, the file `named` of the run's tree, as the text a
/// `content_from` fills in.
pub fn named_text(named: &str, bytes: Vec<u8>) -> Result<String, String> {
    if bytes.len() > CONTENT_FROM_MAX_BYTES {
        return Err(format!(
            "'{named}' of the run's tree is {} bytes; content_from takes a text of at most {CONTENT_FROM_MAX_BYTES}",
            bytes.len()
        ));
    }
    String::from_utf8(bytes).map_err(|_| {
        format!("'{named}' of the run's tree is not UTF-8 text, as content_from needs")
    })
}

/// `written` with each `content_from` replaced by `content`, the text
/// `texts` holds for its path. The rest of the manifest is kept.
pub fn with_named_texts(
    written: &[u8],
    texts: &BTreeMap<String, String>,
) -> Result<String, String> {
    let mut doc: Value = serde_yaml::from_slice(written).map_err(|e| e.to_string())?;
    let resources = doc
        .pointer_mut("/spec/resources")
        .and_then(Value::as_array_mut);
    for r in resources.into_iter().flatten() {
        let Some(text) = str_field(r, "content_from").and_then(|from| texts.get(from)) else {
            continue;
        };
        if let Some(fields) = r.as_object_mut() {
            fields.remove("content_from");
            fields.insert("content".to_string(), Value::String(text.clone()));
        }
    }
    serde_yaml::to_string(&doc).map_err(|e| e.to_string())
}
