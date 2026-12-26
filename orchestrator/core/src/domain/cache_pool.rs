// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Which of a tenant's cache entries a run reads and writes (AEGIS ADR-050 E10)
//!
//! Every entry of a tenant's step cache belongs to a pool. A run writes one
//! pool, its own, and reads two: its own, then the trusted one.
//!
//! - **Trusted.** What Carbon Forge dispatched on a tree's trunk or on a cut
//!   that is taken, for a tree that has cut over, as its workload's token
//!   says ([`WorkloadInitiator::signed_origin`]) and its input too.
//! - **Every other run** has the pool of what it runs: its lane, a cut that
//!   is not taken, its workload's subject, or the tenant's other runs. A run
//!   whose input and token do not agree has a pool apart from all of these. A
//!   proposed run (Carbon Forge ADR-0217 D2.4) and a shadow run (ADR-0229
//!   D1.3) have pools apart from an ordinary run of the same lane.

use serde_json::Value;

use crate::domain::deploy_environment::RunOrigin;
use crate::domain::proposed_run::is_proposed;
use crate::domain::tenant::TenantId;
use crate::domain::workload_identity_exchange::{SignedOrigin, WorkloadInitiator};

const TRUSTED: &str = "trusted";

/// A pool of a tenant's cache entries. A pool never crosses a tenant: every
/// entry is found by its tenant first.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CachePool(String);

impl CachePool {
    pub fn trusted() -> Self {
        Self(TRUSTED.to_string())
    }

    /// The pool an index row names.
    pub fn named(name: impl Into<String>) -> Self {
        Self(name.into())
    }

    /// The pool the run with this `input`, started by `workload` if one
    /// started it, writes. Where the run's files come from is what its
    /// workload's token signed. A run whose input says anything else, or whose
    /// token does not say it, has a pool apart.
    pub fn of_run(input: &Value, workload: Option<&WorkloadInitiator>) -> Self {
        let origin = RunOrigin::of_input(input);
        let on = match &origin {
            RunOrigin::Trunk | RunOrigin::Cut(_) => "trunk".to_string(),
            RunOrigin::Lane(lane) => format!("lane:{lane}"),
            RunOrigin::Candidate => "candidate".to_string(),
            RunOrigin::NoTree => "none".to_string(),
        };
        let by = match workload {
            None => "tenant".to_string(),
            Some(workload) => match workload.signed_tree() {
                Some(tree) => tree.to_string(),
                None => {
                    let subject = workload.src.get("sub").and_then(Value::as_str);
                    format!("other:{}", subject.unwrap_or_default())
                }
            },
        };
        if is_proposed(input) {
            return Self(format!("proposed|{by}|{on}"));
        }
        if workload.is_some_and(WorkloadInitiator::shadows) {
            return Self(format!("shadow|{by}|{on}"));
        }
        match (workload.and_then(|w| w.signed_origin()), &origin) {
            (Some(SignedOrigin::Trunk), RunOrigin::Trunk | RunOrigin::Cut(_)) => Self::trusted(),
            (Some(SignedOrigin::Candidate), RunOrigin::Candidate)
            | (Some(SignedOrigin::Lane), RunOrigin::Lane(_)) => Self(format!("run|{by}|{on}")),
            _ => Self(format!("other|{by}|{on}")),
        }
    }

    pub fn is_trusted(&self) -> bool {
        self.0 == TRUSTED
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The pools a run that writes this one reads, in order.
    pub fn read_from(&self) -> Vec<Self> {
        if self.is_trusted() {
            return vec![self.clone()];
        }
        vec![self.clone(), Self::trusted()]
    }
}

/// The pool of a run, read from its record.
#[async_trait::async_trait]
pub trait CachePools: Send + Sync {
    /// The pool the run `run` of `tenant` writes. A run whose record cannot
    /// be read is an error, never a run of the trusted pool.
    async fn pool_of(&self, tenant: &TenantId, run: uuid::Uuid) -> anyhow::Result<CachePool>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::workload_identity_exchange::MachineTokenBinding;
    use serde_json::json;

    const TREE: &str = "carbon-forge:instance:i:workspace:w:tree:t";

    fn workload(sub: &str, deploy_environment: Option<bool>) -> WorkloadInitiator {
        let mut src = json!({
            "iss": "https://carbonforge.dev",
            "sub": sub,
            "run_on": "trunk",
            "run_event": "lane.landed",
        });
        if let Some(value) = deploy_environment {
            src["deploy_environment"] = json!(value);
        }
        WorkloadInitiator {
            binding: MachineTokenBinding {
                id: uuid::Uuid::new_v4(),
                revision: 1,
            },
            issuer: uuid::Uuid::new_v4(),
            src,
        }
    }

    /// A workload whose token says `claims`; `null` is a claim it lacks.
    fn signed(claims: Value) -> WorkloadInitiator {
        let mut workload = workload(&format!("{TREE}:pipeline:ci"), Some(true));
        for (name, value) in claims.as_object().unwrap() {
            workload.src[name.as_str()] = value.clone();
        }
        workload
    }

    fn pool(pipeline: Value, workload: Option<&WorkloadInitiator>) -> CachePool {
        CachePool::of_run(&json!({ "carbon_pipeline": pipeline }), workload)
    }

    #[test]
    fn only_a_dispatched_run_of_the_trunk_or_a_taken_cut_has_the_common_pool() {
        let forge = workload(&format!("{TREE}:pipeline:ci"), Some(true));
        let trunk = json!({ "tree": "repos/app", "event": "lane.landed" });
        let cut = json!({ "tree": "repos/app", "event": "cut.taken", "cut": "v1" });
        assert!(pool(trunk.clone(), Some(&forge)).is_trusted());
        assert!(pool(cut, Some(&forge)).is_trusted());

        for elsewhere in [
            json!({ "tree": "repos/app", "event": "lane.updated", "lane": "feat/x" }),
            json!({ "tree": "repos/app", "event": "cut.prepared", "cut": "v1" }),
            json!({ "tree": "repos/app", "event": "lane.landed", "proposed": true }),
            json!({}),
        ] {
            assert!(
                !pool(elsewhere.clone(), Some(&forge)).is_trusted(),
                "{elsewhere}"
            );
        }

        // The input alone names no trusted run.
        assert!(!pool(trunk.clone(), None).is_trusted());
        let github = workload("repo:acme/app:pull_request", None);
        assert!(!pool(trunk.clone(), Some(&github)).is_trusted());

        let shadow = workload(&format!("{TREE}:pipeline:ci"), Some(false));
        assert!(!pool(trunk, Some(&shadow)).is_trusted());
    }

    /// What the token says decides, and the input can only narrow it.
    #[test]
    fn a_runs_pool_follows_what_its_token_says() {
        let trunk = json!({ "tree": "repos/app", "event": "lane.landed" });
        let cut = json!({ "tree": "repos/app", "event": "cut.taken", "cut": "v1" });
        let prepared = json!({ "tree": "repos/app", "event": "cut.prepared", "cut": "v2" });
        for event in ["lane.landed", "cut.taken", "schedule", "manual"] {
            let landed = signed(json!({ "run_event": event }));
            assert!(pool(trunk.clone(), Some(&landed)).is_trusted(), "{event}");
            assert!(pool(cut.clone(), Some(&landed)).is_trusted(), "{event}");
        }
        let candidate = signed(json!({ "run_event": "cut.prepared" }));
        let candidates = pool(prepared.clone(), Some(&candidate));
        assert!(!candidates.is_trusted());
        for input in [&trunk, &cut] {
            assert!(!pool(input.clone(), Some(&candidate)).is_trusted());
        }

        for claims in [
            json!({ "run_on": "lane", "run_event": "lane.updated" }),
            json!({ "run_on": "lane", "run_event": "manual" }),
            json!({ "run_on": "lane", "run_event": "cut.prepared" }),
            json!({ "run_on": null }),
            json!({ "run_on": null, "run_event": "cut.prepared" }),
            json!({ "run_event": null }),
            json!({ "run_event": "pipeline.concluded" }),
            json!({ "iss": "https://ci.example.com" }),
            json!({ "iss": "https://ci.example.com", "run_event": "cut.prepared" }),
            json!({ "sub": "carbon-forge:instance:i:workspace:w" }),
        ] {
            let workload = signed(claims.clone());
            for input in [&trunk, &cut, &prepared] {
                let pool = pool(input.clone(), Some(&workload));
                assert!(!pool.is_trusted(), "{claims} with {input}");
                assert_ne!(pool, candidates, "{claims} with {input}");
            }
        }

        // Another issuer's run shares no pool with the tree it names.
        let lane = json!({ "tree": "repos/app", "lane": "feat/x" });
        let own = signed(json!({ "run_on": "lane", "run_event": "lane.updated" }));
        let mut other = own.clone();
        other.src["iss"] = json!("https://ci.example.com");
        assert_ne!(pool(lane.clone(), Some(&own)), pool(lane, Some(&other)));
    }

    #[test]
    fn runs_that_run_different_code_write_different_pools() {
        let forge = signed(json!({ "run_on": "lane", "run_event": "lane.updated" }));
        let other = workload(
            "carbon-forge:instance:i:workspace:v:tree:t:pipeline:ci",
            Some(true),
        );
        let shadow = workload(&format!("{TREE}:pipeline:ci"), Some(false));
        let lane = |name: &str| json!({ "tree": "repos/app", "lane": name });
        let mut proposed = lane("feat/x");
        proposed["proposed"] = json!(true);
        let pools = [
            pool(lane("feat/x"), Some(&forge)),
            pool(lane("feat/y"), Some(&forge)),
            pool(lane("feat/x"), Some(&other)),
            pool(lane("feat/x"), Some(&shadow)),
            pool(proposed, Some(&forge)),
            pool(lane("feat/x"), None),
            CachePool::trusted(),
        ];
        let distinct: std::collections::HashSet<_> = pools.iter().collect();
        assert_eq!(distinct.len(), pools.len(), "{pools:?}");

        // Two pipelines of one tree on one lane share its pool.
        let mut deploy = forge.clone();
        deploy.src["sub"] = json!(format!("{TREE}:pipeline:deploy"));
        assert_eq!(pool(lane("feat/x"), Some(&deploy)), pools[0]);
    }

    /// A lane's run has its lane's pool, whatever the lane is called.
    #[test]
    fn a_lane_has_its_own_pool_whatever_its_name() {
        for lane in ["trusted", "trunk"] {
            assert!(!pool(json!({ "lane": lane }), None).is_trusted());
        }
    }

    #[test]
    fn a_run_reads_its_own_pool_then_the_common_one() {
        let own = CachePool::named("run|tenant|none");
        assert_eq!(own.read_from(), vec![own.clone(), CachePool::trusted()]);
        assert_eq!(
            CachePool::trusted().read_from(),
            vec![CachePool::trusted()],
            "a run of the common pool reads that pool alone"
        );
    }
}
