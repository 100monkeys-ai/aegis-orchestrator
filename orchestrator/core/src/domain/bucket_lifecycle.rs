// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What an R2 bucket deletes by age, as a `ProviderState` declares it (AEGIS
//! ADR-157 D11): the `r2_bucket_lifecycle` kind of the `cloudflare`
//! generator.
//!
//! `delete_after_days` maps a prefix to a number of days. It is the whole of
//! what the bucket may delete by age: a rule of the bucket that deletes or
//! moves other objects is dropped, and `{}` means that nothing is deleted. A
//! prefix is a folder and never empty, because a rule without one deletes
//! every object of the bucket, also those that are still wanted and only old.
//!
//! Cloudflare takes all rules of a bucket in one write. Those that touch no
//! object, as the one that clears unfinished uploads, are sent back as they
//! were read.

use serde_json::{json, Value};

use crate::domain::manifest_reading::unfit;
use crate::domain::provider_state::{bucket_ok, ProviderStateSpec};

/// The longest age a rule may name: ten years.
const MAX_DAYS: u64 = 3650;

/// The objects of one bucket that go after a time.
#[derive(Debug, Clone, PartialEq)]
pub struct BucketLifecycle {
    account: String,
    bucket: String,
    /// Each prefix with its days.
    rules: Vec<(String, u64)>,
}

/// A folder in a bucket: letters, digits, '-', '_', '.' and '/', with a '/'
/// at the end and none at the start.
fn folder_ok(prefix: &str) -> bool {
    prefix.len() <= 200
        && prefix.ends_with('/')
        && prefix.split_terminator('/').all(|name| !name.is_empty())
        && prefix
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c))
}

impl BucketLifecycle {
    pub fn from_resource(r: &Value, spec: &ProviderStateSpec) -> Result<Self, String> {
        let text = |field: &str| r.get(field).and_then(Value::as_str);
        let bucket = text("bucket").ok_or("needs bucket, the R2 bucket's name")?;
        if !bucket_ok(bucket) {
            return Err("bucket must be an R2 bucket's name".into());
        }
        if text("state") == Some("absent") {
            return Err(
                "cannot be absent: declare delete_after_days: {} for a bucket that deletes nothing"
                    .into(),
            );
        }
        let known = ["id", "kind", "state", "bucket", "delete_after_days"];
        let mut fields = r.as_object().into_iter().flat_map(|o| o.keys());
        if fields.any(|f| !known.contains(&f.as_str())) {
            return Err("takes only bucket and delete_after_days".into());
        }
        let declared = r
            .get("delete_after_days")
            .and_then(Value::as_object)
            .ok_or("needs delete_after_days, the days for each prefix, as { gone/: 30 }")?;
        if let Some(which) = unfit(declared, |prefix, _| folder_ok(prefix)) {
            return Err(format!(
                "delete_after_days: each prefix must be a folder as gone/; without one the rule would delete every object ({which})"
            ));
        }
        let whole = |days: &Value| days.as_u64().filter(|d| (1..=MAX_DAYS).contains(d));
        if let Some(which) = unfit(declared, |_, days| whole(days).is_some()) {
            return Err(format!(
                "delete_after_days: each number of days must be whole, from 1 to {MAX_DAYS} ({which})"
            ));
        }
        let rules = declared
            .iter()
            .filter_map(|(prefix, days)| Some((prefix.clone(), whole(days)?)))
            .collect();
        let account = spec
            .account_id
            .clone()
            .ok_or("needs spec.account_id: the bucket belongs to an account")?;
        Ok(Self {
            account,
            bucket: bucket.to_string(),
            rules,
        })
    }

    /// The code `cloudflare.execute` runs for this bucket's rules, answering
    /// `{status, diff}`. Everything declared is one JSON literal.
    pub fn code(&self, check: bool) -> String {
        let rules: Vec<Value> = self
            .rules
            .iter()
            .map(|(prefix, days)| json!({ "prefix": prefix, "days": days }))
            .collect();
        let want = json!({
            "account": self.account,
            "bucket": self.bucket,
            "rules": rules,
            "check": check,
        });
        format!("async () => {{\n  const want = {want};\n{CODE}")
    }
}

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
  const words = (w) => "delete objects under " + w.prefix + " after " + w.days + " days";
  const buckets = "/accounts/" + want.account + "/r2/buckets";
  const listed = await ask({ method: "GET", path: buckets + "?name_contains=" + encodeURIComponent(want.bucket) + "&per_page=1000" });
  if (!listed || listed.success === false || !listed.result || !Array.isArray(listed.result.buckets)) return failed("reading the buckets", listed);
  if (!listed.result.buckets.some((b) => b.name === want.bucket)) {
    const none = "no bucket " + want.bucket + " yet";
    if (!want.check) return { status: "failed", diff: none + ": apply the bucket first" };
    return { status: "changed", diff: none + (want.rules.length ? "; would " + want.rules.map(words).join(", ") : "") };
  }
  const path = buckets + "/" + want.bucket + "/lifecycle";
  const held = await ask({ method: "GET", path });
  const rules = held && held.success !== false && held.result ? held.result.rules || [] : null;
  if (!Array.isArray(rules)) return failed("reading the rules of " + want.bucket, held);
  const moves = (r) => (r.storageClassTransitions || []).length > 0;
  const is = (r, w) => {
    const age = (r.deleteObjectsTransition || {}).condition || {};
    return r.enabled !== false && !moves(r) && (r.conditions || {}).prefix === w.prefix && age.type === "Age" && age.maxAge === w.days * 86400;
  };
  const missing = want.rules.filter((w) => !rules.some((r) => is(r, w)));
  const extra = rules.filter((r) => (r.deleteObjectsTransition || moves(r)) && !want.rules.some((w) => is(r, w)));
  if (missing.length === 0 && extra.length === 0) return { status: "ok", diff: "in place" };
  const change = [...missing.map(words), ...extra.map((r) => "drop the rule " + (r.id || "without a name"))].join(", ");
  if (want.check) return { status: "changed", diff: "would " + change };
  const body = {
    rules: [
      ...rules.filter((r) => !extra.includes(r)),
      ...missing.map((w) => ({
        id: "delete " + w.prefix + " after " + w.days + " days",
        enabled: true,
        conditions: { prefix: w.prefix },
        deleteObjectsTransition: { condition: { type: "Age", maxAge: w.days * 86400 } },
      })),
    ],
  };
  const written = await ask({ method: "PUT", path, body });
  if (!written || written.success === false) return failed("setting the rules of " + want.bucket, written);
  return { status: "changed", diff: change };
}"#;
