// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a run holds on a node is kept while the run may go on, and freed
//! once its record says that it ended.

use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::Mutex;
use uuid::Uuid;

use super::held_runs::{HeldByRuns, HeldRuns, RunRecords};

/// The runs on record as ended; `None` is a store that does not answer.
#[derive(Default)]
struct Records(Mutex<Option<Vec<Uuid>>>);

impl Records {
    fn say(&self, ended: Option<Vec<Uuid>>) {
        *self.0.lock() = ended;
    }
}

#[async_trait]
impl RunRecords for Records {
    async fn ended(&self, _: &[Uuid]) -> anyhow::Result<Vec<Uuid>> {
        self.0
            .lock()
            .clone()
            .ok_or_else(|| anyhow::anyhow!("no answer"))
    }
}

/// What this node holds, and the runs it was told to free.
#[derive(Default)]
struct Held {
    runs: Mutex<HashSet<Uuid>>,
    freed: Mutex<Vec<Uuid>>,
}

#[async_trait]
impl HeldByRuns for Held {
    fn what(&self) -> &'static str {
        "test holdings"
    }

    async fn runs(&self) -> Vec<Uuid> {
        self.runs.lock().iter().copied().collect()
    }

    async fn free(&self, run: Uuid) {
        self.runs.lock().remove(&run);
        self.freed.lock().push(run);
    }
}

fn world(runs: &[Uuid]) -> (Arc<Records>, Arc<Held>, HeldRuns) {
    let records = Arc::new(Records::default());
    let held = Arc::new(Held::default());
    held.runs.lock().extend(runs);
    let compared = HeldRuns::new(records.clone(), held.clone());
    (records, held, compared)
}

/// A run that goes on, and one that is starting and is not on record yet,
/// are both not among the ended ones.
#[tokio::test]
async fn a_run_not_on_record_as_ended_keeps_everything() {
    let (going, starting) = (Uuid::new_v4(), Uuid::new_v4());
    let (records, held, compared) = world(&[going, starting]);
    records.say(Some(Vec::new()));
    for _ in 0..3 {
        compared.pass().await;
    }
    assert!(held.freed.lock().is_empty());
}

/// The first pass that finds a run ended leaves it: a step or an agent of it
/// may still be finishing here.
#[tokio::test]
async fn a_run_found_ended_in_two_passes_in_a_row_is_freed_once() {
    let (ended, going) = (Uuid::new_v4(), Uuid::new_v4());
    let (records, held, compared) = world(&[ended, going]);
    records.say(Some(vec![ended]));
    compared.pass().await;
    assert!(held.freed.lock().is_empty(), "freed in the first pass");
    compared.pass().await;
    assert_eq!(*held.freed.lock(), vec![ended]);
    compared.pass().await;
    assert_eq!(*held.freed.lock(), vec![ended], "freed again");
    assert_eq!(held.runs().await, vec![going]);
}

#[tokio::test]
async fn records_that_cannot_be_read_free_nothing_and_the_passes_start_again() {
    let run = Uuid::new_v4();
    let (records, held, compared) = world(&[run]);
    records.say(Some(vec![run]));
    compared.pass().await;
    records.say(None);
    compared.pass().await;
    records.say(Some(vec![run]));
    compared.pass().await;
    assert!(
        held.freed.lock().is_empty(),
        "the two passes did not follow each other"
    );
    compared.pass().await;
    assert_eq!(*held.freed.lock(), vec![run]);
}

/// Records that name a run this node holds nothing for free nothing.
#[tokio::test]
async fn a_run_this_node_does_not_hold_is_left_alone() {
    let (here, elsewhere) = (Uuid::new_v4(), Uuid::new_v4());
    let (records, held, compared) = world(&[here]);
    records.say(Some(vec![elsewhere]));
    for _ in 0..3 {
        compared.pass().await;
    }
    assert!(held.freed.lock().is_empty());
}
