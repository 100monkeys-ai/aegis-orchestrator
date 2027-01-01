// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! How long an R2 bucket keeps every object, as a `ProviderState` declares it
//! (AEGIS ADR-157 D11): the `r2_bucket_lock` kind of the `cloudflare`
//! generator.
//!
//! `keep_days` is the least time for which no object of the bucket can be
//! overwritten or deleted. The kind only ever lengthens that time: a rule that
//! keeps the whole bucket longer is in place, and every other rule is sent
//! back as it was read, because Cloudflare replaces all lock rules of a bucket
//! in one write and the longest one counts. A lock is shortened or taken away
//! by a person, never by a state.

use serde_json::{json, Value};

use crate::domain::provider_state::{bucket_ok, ProviderStateSpec};

/// The longest time a lock may name: ten years.
const MAX_DAYS: u64 = 3650;

/// The least time for which one bucket keeps its objects.
#[derive(Debug, Clone, PartialEq)]
pub struct BucketLock {
    account: String,
    bucket: String,
    days: u64,
}

impl BucketLock {
    pub fn from_resource(r: &Value, spec: &ProviderStateSpec) -> Result<Self, String> {
        let text = |field: &str| r.get(field).and_then(Value::as_str);
        let bucket = text("bucket").ok_or("needs bucket, the R2 bucket's name")?;
        if !bucket_ok(bucket) {
            return Err(format!("bucket {bucket:?} is not an R2 bucket's name"));
        }
        if text("state") == Some("absent") {
            return Err("cannot be absent: no state takes a bucket's lock away".into());
        }
        let known = ["id", "kind", "state", "bucket", "keep_days"];
        let mut fields = r.as_object().into_iter().flat_map(|o| o.keys());
        if let Some(other) = fields.find(|f| !known.contains(&f.as_str())) {
            return Err(format!(
                "does not take {other}: only bucket and keep_days"
            ));
        }
        let days = r
            .get("keep_days")
            .and_then(Value::as_u64)
            .filter(|d| (1..=MAX_DAYS).contains(d))
            .ok_or_else(|| format!("needs keep_days, a whole number from 1 to {MAX_DAYS}"))?;
        let account = spec
            .account_id
            .clone()
            .ok_or("needs spec.account_id: the bucket belongs to an account")?;
        Ok(Self {
            account,
            bucket: bucket.to_string(),
            days,
        })
    }

    /// The code `cloudflare.execute` runs for this bucket's lock, answering
    /// `{status, diff}`. Everything declared is one JSON literal.
    pub fn code(&self, check: bool) -> String {
        let want = json!({
            "account": self.account,
            "bucket": self.bucket,
            "days": self.days,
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
  const change = "keep every object for " + want.days + " days";
  const buckets = "/accounts/" + want.account + "/r2/buckets";
  const listed = await ask({ method: "GET", path: buckets + "?name_contains=" + encodeURIComponent(want.bucket) + "&per_page=1000" });
  if (!listed || listed.success === false || !listed.result || !Array.isArray(listed.result.buckets)) return failed("reading the buckets", listed);
  if (!listed.result.buckets.some((b) => b.name === want.bucket)) {
    const none = "no bucket " + want.bucket + " yet";
    if (!want.check) return { status: "failed", diff: none + ": apply the bucket first" };
    return { status: "changed", diff: none + "; would " + change };
  }
  const path = buckets + "/" + want.bucket + "/lock";
  const held = await ask({ method: "GET", path });
  // Cloudflare marks `rules` optional: a result without it has none. Any other
  // answer without a list is no empty list: the write below would drop the
  // rules it did not see.
  const lock = held && held.success !== false ? held.result : null;
  const known = lock && typeof lock === "object" && !Array.isArray(lock) && (lock.rules === undefined || Array.isArray(lock.rules));
  if (!known) return failed("reading the lock of " + want.bucket, held);
  const rules = lock.rules || [];
  const seconds = want.days * 86400;
  const keeps = (r) => {
    const c = r.condition || {};
    return r.enabled === true && !r.prefix && (c.type === "Indefinite" || (c.type === "Age" && c.maxAgeSeconds >= seconds));
  };
  if (rules.some(keeps)) return { status: "ok", diff: "in place" };
  if (want.check) return { status: "changed", diff: "would " + change };
  const id = "keep-" + want.days + "-days";
  const body = {
    rules: [
      ...rules.filter((r) => r.id !== id),
      { id, enabled: true, condition: { type: "Age", maxAgeSeconds: seconds } },
    ],
  };
  const written = await ask({ method: "PUT", path, body });
  if (!written || written.success === false) return failed("setting the lock of " + want.bucket, written);
  return { status: "changed", diff: change };
}"#;
