// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! One entry of a Workers KV namespace, as a `ProviderState` declares it
//! (AEGIS ADR-157 D11): the `kv_entry` kind of the `cloudflare` generator.
//!
//! An entry is a setting that an app reads while it runs, so a change takes
//! effect without a deploy. `namespace` is the namespace's title: Cloudflare
//! gives its id only when it is made, and one state may declare both. The value
//! is text, written as it is declared; an app that wants JSON is given JSON in
//! that text. Only the declared key is read and written.
//!
//! A plan tells the value before and after. An entry is for a setting, never
//! for a secret.

use serde_json::{json, Value};

use crate::domain::provider_state::{database_ok, ProviderStateSpec};

/// The most bytes of a value a state declares, and of a key Cloudflare takes.
const MAX_VALUE: usize = 4096;
const MAX_KEY: usize = 512;

/// A key: letters, digits and `-_.:/`, and not a path's `.` or `..`.
fn key_ok(s: &str) -> bool {
    (1..=MAX_KEY).contains(&s.len())
        && s != "."
        && s != ".."
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.:/".contains(c))
}

/// One key of a namespace and the text it holds; `None` when it is to be gone.
#[derive(Debug, Clone, PartialEq)]
pub struct KvEntry {
    account: String,
    namespace: String,
    key: String,
    value: Option<String>,
}

impl KvEntry {
    pub fn from_resource(r: &Value, spec: &ProviderStateSpec) -> Result<Self, String> {
        let text = |field: &str| r.get(field).and_then(Value::as_str);
        let namespace = text("namespace").ok_or("needs namespace, the KV namespace's title")?;
        if !database_ok(namespace) {
            return Err("namespace must be a KV namespace's title".into());
        }
        let key = text("key").ok_or("needs key, the entry's name")?;
        if !key_ok(key) {
            return Err(format!(
                "key must be 1 to {MAX_KEY} letters, digits or any of - _ . : /"
            ));
        }
        let known = ["id", "kind", "state", "namespace", "key", "value"];
        let mut fields = r.as_object().into_iter().flat_map(|o| o.keys());
        if fields.any(|f| !known.contains(&f.as_str())) {
            return Err("takes only namespace, key and value".into());
        }
        let value = if text("state") == Some("absent") {
            if r.get("value").is_some() {
                return Err("an absent entry takes no value".into());
            }
            None
        } else {
            let value = text("value")
                .filter(|v| (1..=MAX_VALUE).contains(&v.len()))
                .ok_or_else(|| {
                    format!(
                        "needs value, text of 1 to {MAX_VALUE} bytes; quote on, off and numbers"
                    )
                })?;
            Some(value.to_string())
        };
        let account = spec
            .account_id
            .clone()
            .ok_or("needs spec.account_id: the namespace belongs to an account")?;
        Ok(Self {
            account,
            namespace: namespace.to_string(),
            key: key.to_string(),
            value,
        })
    }

    /// The code `cloudflare.execute` runs for this entry, answering
    /// `{status, diff}`. Everything declared is one JSON literal.
    pub fn code(&self, check: bool) -> String {
        let mut want = json!({
            "account": self.account,
            "namespace": self.namespace,
            "key": self.key,
            "present": self.value.is_some(),
            "check": check,
        });
        if let Some(value) = &self.value {
            want["value"] = json!(value);
        }
        format!("async () => {{\n  const want = {want};\n{CODE}")
    }
}

/// An entry is read with `bulk/get`, a POST that changes nothing, because the
/// address of one value answers its bare bytes and not Cloudflare's JSON.
const CODE: &str = r#"  const ask = async (request) => {
    try {
      return await cloudflare.request(request);
    } catch (e) {
      return { success: false, errors: [String((e && e.message) || e)] };
    }
  };
  const failed = (what, res) => ({
    status: "failed",
    diff: (what + " failed: " + JSON.stringify(res && Array.isArray(res.errors) && res.errors.length ? res.errors : res)).slice(0, 600),
  });
  const shown = (v) => JSON.stringify(String(v).slice(0, 200));
  const namespaces = "/accounts/" + want.account + "/storage/kv/namespaces";
  const found = [];
  for (let page = 1; page <= 100; page++) {
    const listed = await ask({ method: "GET", path: namespaces + "?per_page=100&order=title&direction=asc&page=" + page });
    if (!listed || listed.success === false || !Array.isArray(listed.result)) return failed("reading the KV namespaces", listed);
    found.push(...listed.result.filter((n) => n.title === want.namespace));
    if (listed.result.length < 100) break;
  }
  if (found.length > 1) return { status: "failed", diff: found.length + " namespaces are called " + want.namespace };
  if (!found.length) {
    if (!want.present) return { status: "ok", diff: "absent" };
    const none = "no namespace " + want.namespace + " yet";
    if (!want.check) return { status: "failed", diff: none + ": apply the namespace first" };
    return { status: "changed", diff: none + "; would set " + want.key + " to " + shown(want.value), object: "added" };
  }
  const base = namespaces + "/" + found[0].id;
  const read = await ask({ method: "POST", path: base + "/bulk/get", body: { keys: [want.key] } });
  const values = read && read.success !== false && read.result ? read.result.values : null;
  if (!values || typeof values !== "object") return failed("reading " + want.key, read);
  const have = values[want.key] ?? null;
  if (!want.present) {
    if (have === null) return { status: "ok", diff: "absent" };
    if (want.check) return { status: "changed", diff: "would delete " + want.key + ", now " + shown(have), object: "removed" };
    const gone = await ask({ method: "DELETE", path: base + "/values/" + encodeURIComponent(want.key) });
    if (!gone || gone.success === false) return failed("deleting " + want.key, gone);
    return { status: "changed", diff: "deleted " + want.key + ", was " + shown(have), object: "removed" };
  }
  if (have === want.value) return { status: "ok", diff: "in place", equal: [want.key] };
  const change = have === null
    ? "set " + want.key + " to " + shown(want.value) + "; it has no value"
    : "set " + want.key + " from " + shown(have) + " to " + shown(want.value);
  const told = have === null ? { object: "added" } : { differs: [{ name: want.key, from: have, to: want.value }] };
  if (want.check) return { status: "changed", diff: "would " + change, ...told };
  const written = await ask({ method: "PUT", path: base + "/bulk", body: [{ key: want.key, value: want.value }] });
  const missed = written && written.result && written.result.unsuccessful_keys;
  if (!written || written.success === false || (Array.isArray(missed) && missed.length)) return failed("setting " + want.key, written);
  return { status: "changed", diff: change, ...told };
}"#;
