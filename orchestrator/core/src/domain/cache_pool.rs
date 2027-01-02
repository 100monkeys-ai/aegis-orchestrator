// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Which of a tenant's cache entries a run reads and writes (AEGIS ADR-050 E10)
//!
//! Every entry of a tenant's step cache belongs to a pool. A run writes one
//! pool, its own, and reads at most two: its own, then the trusted one of
//! the tree its workload's token signed (E13). A run whose token signs no
//! tree reads its own alone.
//!
//! - **Trusted, one for each tree.** What Carbon Forge dispatched on that
//!   tree's trunk or on a cut of it that is taken, for a tree that has cut
//!   over, as its workload's token says
//!   ([`WorkloadInitiator::signed_origin`]) and its input too. The pool is
//!   named by the tree the token signed, never by the input.
//! - **Every other run** has the pool of what it runs: its lane, a cut that
//!   is not taken, its workload's subject, or the tenant's other runs. A run
//!   whose input and token do not agree has a pool apart from all of these. A
//!   proposed run (Carbon Forge ADR-0217 D2.4) and a shadow run (ADR-0229
//!   D1.3) have pools apart from an ordinary run of the same lane.
//! - **A run that carries a lane's code** ([`carries_lane_code`]) shares no
//!   pool with one that carries none, also where its pipeline names no lane.

use std::collections::BTreeSet;

use serde_json::Value;

use crate::domain::deploy_environment::RunOrigin;
use crate::domain::execution::STARTED_FROM_INPUT_KEY;
use crate::domain::proposed_run::{carries_lane_code, is_proposed};
use crate::domain::run_tree::TREES_INPUT_KEY;
use crate::domain::tenant::TenantId;
use crate::domain::workload_identity_exchange::{SignedOrigin, WorkloadInitiator};

/// How the name of a tree's trusted pool begins. An entry saved under the
/// bare word, before each tree had its own, is in no run's pool.
const TRUSTED: &str = "trusted|";

/// A pool of a tenant's cache entries. A pool never crosses a tenant: every
/// entry is found by its tenant first.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CachePool(String);

impl CachePool {
    /// The trusted pool of `tree`, as a workload's token names the tree.
    pub fn trusted(tree: &str) -> Self {
        Self(format!("{TRUSTED}{tree}"))
    }

    /// The pool an index row names.
    pub fn named(name: impl Into<String>) -> Self {
        Self(name.into())
    }

    /// The pool the run with this `input`, started by `workload` if one
    /// started it, writes. Where the run's files come from is what its
    /// workload's token signed, and the lane is the one it names. A run whose
    /// input says anything else, or whose token does not say it, has a pool
    /// apart. A run of a lane's own pipeline file is a proposed run here.
    pub fn of_run(input: &Value, workload: Option<&WorkloadInitiator>) -> Self {
        let origin = RunOrigin::of_input(input);
        let unlanded = carries_lane_code(input, workload);
        let on = match &origin {
            RunOrigin::Lane(lane) => format!("lane:{lane}"),
            _ if unlanded => format!("unlanded:{}", other_lanes(input)),
            RunOrigin::Trunk | RunOrigin::Cut(_) => "trunk".to_string(),
            RunOrigin::Release(release) => format!("release:{release}"),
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
        let signed = workload.and_then(WorkloadInitiator::signed_origin);
        let signed_lane = workload.and_then(WorkloadInitiator::signed_lane);
        match (signed, &origin) {
            (Some(SignedOrigin::Lane), RunOrigin::Lane(lane))
                if signed_lane == Some(lane.as_str()) => {}
            (Some(SignedOrigin::Lane), _) => {
                let lane = signed_lane.unwrap_or_default();
                return Self(format!("apart|{by}|lane:{lane}"));
            }
            (Some(SignedOrigin::Candidate), RunOrigin::Candidate) => {}
            (Some(SignedOrigin::Candidate), _) if unlanded => {
                return Self(format!("apart|{by}|candidate|{on}"));
            }
            (Some(SignedOrigin::Candidate), _) => {
                return Self(format!("apart|{by}|candidate"));
            }
            _ => {}
        }
        if is_proposed(input) || workload.is_some_and(WorkloadInitiator::runs_a_lanes_own_file) {
            return Self(format!("proposed|{by}|{on}"));
        }
        if workload.is_some_and(WorkloadInitiator::shadows) {
            return Self(format!("shadow|{by}|{on}"));
        }
        match (signed, &origin) {
            (Some(SignedOrigin::Trunk), RunOrigin::Trunk | RunOrigin::Cut(_)) if !unlanded => {
                // A signed origin has a signed tree, and `by` is that tree.
                Self::trusted(&by)
            }
            (Some(SignedOrigin::Candidate), RunOrigin::Candidate)
            | (Some(SignedOrigin::Lane), RunOrigin::Lane(_)) => Self(format!("run|{by}|{on}")),
            _ => Self(format!("other|{by}|{on}")),
        }
    }

    /// Whether it is some tree's trusted pool.
    pub fn is_trusted(&self) -> bool {
        self.0.starts_with(TRUSTED)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The pools of one run: the one it writes, and the trusted one of the tree
/// its workload's token signed, where it signed one (E13).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunPools {
    own: CachePool,
    trusted: Option<CachePool>,
}

impl RunPools {
    pub fn new(own: CachePool, trusted: Option<CachePool>) -> Self {
        Self { own, trusted }
    }

    /// The pools of the run with this `input`, started by `workload` if one
    /// started it. The tree is the one the token signed: a tree that only
    /// the input names opens no pool.
    pub fn of_run(input: &Value, workload: Option<&WorkloadInitiator>) -> Self {
        let tree = workload.and_then(WorkloadInitiator::signed_tree);
        let own = CachePool::of_run(input, workload);
        Self::new(own, tree.map(CachePool::trusted))
    }

    /// The pool it writes.
    pub fn own(&self) -> &CachePool {
        &self.own
    }

    /// The pools it reads, in order.
    pub fn read_from(&self) -> Vec<CachePool> {
        let trusted = self.trusted.iter().filter(|trusted| **trusted != self.own);
        std::iter::once(&self.own).chain(trusted).cloned().collect()
    }
}

/// The lanes `input` names for its files and for the run it was started from,
/// each once and in order, as a JSON list.
fn other_lanes(input: &Value) -> String {
    let trees = input.get(TREES_INPUT_KEY).and_then(Value::as_array);
    let of_files = trees.into_iter().flatten();
    let started_from = input.get(STARTED_FROM_INPUT_KEY);
    let lanes: BTreeSet<&str> = of_files
        .chain(started_from)
        .filter_map(|from| from.get("lane")?.as_str())
        .collect();
    serde_json::json!(lanes).to_string()
}

/// The pool of a run, read from its record.
#[async_trait::async_trait]
pub trait CachePools: Send + Sync {
    /// The pools of the run `run` of `tenant`. A run whose record cannot be
    /// read is an error, never a run of a trusted pool.
    async fn pool_of(&self, tenant: &TenantId, run: uuid::Uuid) -> anyhow::Result<RunPools>;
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

    /// The workload of a run on the lane `lane`, as its token names it.
    fn on_lane(lane: &str) -> WorkloadInitiator {
        signed(json!({ "run_on": "lane", "run_event": "lane.updated", "lane": lane }))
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
        let own = on_lane("feat/x");
        let mut other = own.clone();
        other.src["iss"] = json!("https://ci.example.com");
        assert_ne!(pool(lane.clone(), Some(&own)), pool(lane, Some(&other)));
    }

    /// A release can hold fixes that are not on the trunk, so a run on one
    /// writes a pool of its own, whatever started it.
    #[test]
    fn a_run_on_a_release_does_not_write_the_trusted_pool() {
        let on = |event: &str, release: i64| {
            let workload = signed(json!({ "run_event": event }));
            let pipeline = json!({ "tree": "repos/app", "event": event, "release": release });
            pool(pipeline, Some(&workload))
        };
        for event in ["release.made", "manual"] {
            assert!(!on(event, 3).is_trusted(), "{event}");
            assert_ne!(on(event, 3), on(event, 4), "{event}");
        }
    }

    #[test]
    fn runs_that_run_different_code_write_different_pools() {
        let forge = on_lane("feat/x");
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
            pool(lane("feat/y"), Some(&on_lane("feat/y"))),
            pool(lane("feat/x"), Some(&other)),
            pool(lane("feat/x"), Some(&shadow)),
            pool(proposed, Some(&forge)),
            pool(lane("feat/x"), None),
            CachePool::trusted(TREE),
        ];
        let distinct: std::collections::HashSet<_> = pools.iter().collect();
        assert_eq!(distinct.len(), pools.len(), "{pools:?}");

        // Two pipelines of one tree on one lane share its pool.
        let mut deploy = forge.clone();
        deploy.src["sub"] = json!(format!("{TREE}:pipeline:deploy"));
        assert_eq!(pool(lane("feat/x"), Some(&deploy)), pools[0]);
    }

    /// A run keeps to the lane, and to the cut, its token names: an input that
    /// names another place shares no pool with the runs of that place.
    #[test]
    fn a_run_whose_input_names_another_place_has_a_pool_apart() {
        let trunk = json!({ "tree": "repos/app", "event": "lane.landed" });
        let prepared = json!({ "tree": "repos/app", "event": "cut.prepared", "cut": "v2" });
        let lane = |name: &str| json!({ "tree": "repos/app", "lane": name });
        let mut proposed = lane("feat/y");
        proposed["proposed"] = json!(true);

        let y = on_lane("feat/y");
        let candidate = signed(json!({ "run_event": "cut.prepared" }));
        let concluded = signed(json!({ "run_event": "pipeline.concluded" }));
        let of_each_place = [
            pool(lane("feat/y"), Some(&y)),
            pool(proposed.clone(), Some(&y)),
            pool(prepared.clone(), Some(&candidate)),
            pool(trunk.clone(), Some(&concluded)),
            CachePool::trusted(TREE),
        ];
        let x = on_lane("feat/x");
        for input in [&trunk, &prepared, &lane("feat/y"), &proposed] {
            let apart = pool(input.clone(), Some(&x));
            assert!(!of_each_place.contains(&apart), "{input}");
            assert_ne!(apart, pool(lane("feat/x"), Some(&x)), "{input}");
        }
        for input in [&trunk, &lane("feat/y"), &proposed] {
            let apart = pool(input.clone(), Some(&candidate));
            assert!(!of_each_place.contains(&apart), "{input}");
        }
        // A token that names no lane is not taken for the lane of the input.
        let unnamed = signed(json!({ "run_on": "lane", "run_event": "manual" }));
        assert_ne!(pool(lane("feat/y"), Some(&unnamed)), of_each_place[0]);
    }

    /// A run of a lane's own pipeline file has the pool of a proposed run of
    /// that lane, also when its input does not say that it is one.
    #[test]
    fn a_run_of_a_lanes_own_file_has_a_proposed_runs_pool() {
        let lane = json!({ "tree": "repos/app", "lane": "feat/x" });
        let mut proposed = lane.clone();
        proposed["proposed"] = json!(true);
        let trunks_file = on_lane("feat/x");
        let mut own_file = trunks_file.clone();
        own_file.src["pipeline_from"] = json!("lane");
        let mut said = trunks_file.clone();
        said.src["pipeline_from"] = json!("trunk");

        let of_own_file = pool(lane.clone(), Some(&own_file));
        assert_eq!(of_own_file, pool(proposed, Some(&own_file)));
        assert_ne!(of_own_file, pool(lane.clone(), Some(&trunks_file)));
        assert_eq!(
            pool(lane.clone(), Some(&said)),
            pool(lane, Some(&trunks_file))
        );
    }

    /// A run that carries a lane's code by its files, or because of the run
    /// it was started from, shares no pool with one that carries none,
    /// whatever its pipeline input and its token say.
    #[test]
    fn a_run_that_carries_a_lanes_code_shares_no_pool_with_one_that_carries_none() {
        use crate::domain::execution::STARTED_FROM_INPUT_KEY;
        use std::collections::HashSet;
        let landed = workload(&format!("{TREE}:pipeline:ci"), Some(true));
        let candidate = signed(json!({ "run_event": "cut.prepared" }));
        let concluded = signed(json!({ "run_event": "pipeline.concluded" }));
        let pools = |more: Option<(&str, Value)>| {
            let mut pools = HashSet::new();
            for pipeline in [
                None,
                Some(json!({ "tree": "repos/app" })),
                Some(json!({ "tree": "repos/app", "event": "cut.prepared" })),
            ] {
                let mut input = json!({ "topic": "units" });
                if let Some(pipeline) = pipeline {
                    input["carbon_pipeline"] = pipeline;
                }
                if let Some((key, value)) = &more {
                    input[*key] = value.clone();
                }
                for by in [None, Some(&landed), Some(&candidate), Some(&concluded)] {
                    pools.insert(CachePool::of_run(&input, by));
                }
            }
            pools
        };
        let files = |lane: &str| json!([{ "workspace": "w", "path": "app", "lane": lane }]);
        let of_none = pools(None);
        assert!(of_none.contains(&CachePool::trusted(TREE)));
        for (key, value) in [
            (STARTED_FROM_INPUT_KEY, json!({ "as": "lane" })),
            (STARTED_FROM_INPUT_KEY, json!({ "as": "proposed" })),
            ("trees", files("feat/x")),
            ("trees", json!("app")),
        ] {
            let said = format!("{key}: {value}");
            let shared = pools(Some((key, value)));
            assert!(shared.is_disjoint(&of_none), "{said}: {shared:?}");
        }

        // By hand, each lane's files have a pool of their own.
        let by_hand = |lane: &str| CachePool::of_run(&json!({ "trees": files(lane) }), None);
        assert_ne!(by_hand("feat/x"), by_hand("feat/y"));
        // A run Carbon Forge dispatched on a lane keeps its lane's pool.
        let lane = json!({ "tree": "repos/app", "lane": "feat/x" });
        let with_files = json!({ "carbon_pipeline": lane, "trees": files("feat/x") });
        let own = on_lane("feat/x");
        assert_eq!(
            CachePool::of_run(&with_files, Some(&own)),
            pool(lane, Some(&own))
        );
    }

    /// AEGIS ADR-050 E13: each tree has a common pool of its own.
    #[test]
    fn two_trees_of_a_tenant_have_a_common_pool_each() {
        let trunk = json!({ "tree": "repos/app", "event": "lane.landed" });
        let one = workload(&format!("{TREE}:pipeline:ci"), Some(true));
        let other = workload(
            "carbon-forge:instance:i:workspace:w:tree:u:pipeline:ci",
            Some(true),
        );
        let of_one = pool(trunk.clone(), Some(&one));
        let of_other = pool(trunk, Some(&other));
        assert!(of_one.is_trusted() && of_other.is_trusted());
        assert_ne!(of_one, of_other);
    }

    /// A lane's run has its lane's pool, whatever the lane is called.
    #[test]
    fn a_lane_has_its_own_pool_whatever_its_name() {
        for lane in ["trusted", "trunk"] {
            assert!(!pool(json!({ "lane": lane }), None).is_trusted());
        }
    }

    /// AEGIS ADR-050 E13 items 2 and 3: a run reads its own pool, then the
    /// common one of the tree its token signed, and no other tree's.
    #[test]
    fn a_run_reads_its_own_pool_then_its_trees_common_one() {
        const OTHER: &str = "carbon-forge:instance:i:workspace:w:tree:u";
        let input = |pipeline: Value| json!({ "carbon_pipeline": pipeline });
        let trunk = input(json!({ "tree": "repos/app", "event": "lane.landed" }));
        let lane = input(json!({ "tree": "repos/app", "lane": "feat/x" }));
        let proposed = input(json!({ "tree": "repos/app", "lane": "feat/x", "proposed": true }));
        let landed = workload(&format!("{TREE}:pipeline:ci"), Some(true));
        let elsewhere = workload(&format!("{OTHER}:pipeline:ci"), Some(true));

        let of_trunk = RunPools::of_run(&trunk, Some(&landed));
        assert_eq!(of_trunk.own(), &CachePool::trusted(TREE));
        assert_eq!(
            of_trunk.read_from(),
            vec![CachePool::trusted(TREE)],
            "a run of a common pool reads that pool alone"
        );
        let of_the_other = RunPools::of_run(&trunk, Some(&elsewhere));
        assert_eq!(of_the_other.read_from(), vec![CachePool::trusted(OTHER)]);

        // A lane's run, a proposed one and a shadow of the trunk read their
        // own tree's common pool after their own.
        let shadow = workload(&format!("{TREE}:pipeline:ci"), Some(false));
        for (input, by) in [
            (&lane, on_lane("feat/x")),
            (&proposed, on_lane("feat/x")),
            (&trunk, shadow),
        ] {
            let pools = RunPools::of_run(input, Some(&by));
            assert!(!pools.own().is_trusted(), "{input}");
            assert_eq!(
                pools.read_from(),
                vec![pools.own().clone(), CachePool::trusted(TREE)],
                "{input}"
            );
        }

        // A run whose token signs no tree reads its own pool alone, whatever
        // tree its input names.
        let unsigned = workload("repo:acme/app:pull_request", None);
        for by in [None, Some(&unsigned)] {
            for input in [&trunk, &lane] {
                let pools = RunPools::of_run(input, by);
                assert_eq!(pools.read_from(), vec![pools.own().clone()], "{input}");
            }
        }

        // An entry saved before each tree had its own pool is in none.
        let before = CachePool::named("trusted");
        assert!(!before.is_trusted());
        assert!(!of_trunk.read_from().contains(&before));
    }
}
