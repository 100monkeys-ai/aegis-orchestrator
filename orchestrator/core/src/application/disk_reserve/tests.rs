// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
use super::*;
use parking_lot::Mutex;
use uuid::Uuid;

const GIB: u64 = 1_073_741_824;

/// A disk of 100 GiB whose free space is what the test says.
#[derive(Default)]
struct Disk(Mutex<Option<Space>>);

impl Disk {
    fn has(&self, available_mib: u64) {
        *self.0.lock() = Some(Space {
            total: 100 * GIB,
            available: available_mib * 1_048_576,
        });
    }
}

impl DiskSpace for Disk {
    fn space(&self) -> Option<Space> {
        *self.0.lock()
    }
}

#[derive(Default)]
struct Engine {
    running: Mutex<Vec<StepContainer>>,
    stopped: Mutex<Vec<String>>,
    listed: Mutex<usize>,
    refuses: bool,
}

#[async_trait]
impl StepDisk for Engine {
    async fn running(&self) -> Result<Vec<StepContainer>, String> {
        *self.listed.lock() += 1;
        Ok(self.running.lock().clone())
    }
    async fn stop(&self, id: &str) -> Result<(), String> {
        if self.refuses {
            return Err("no such container".to_string());
        }
        self.stopped.lock().push(id.to_string());
        self.running.lock().retain(|c| c.id != id);
        Ok(())
    }
}

#[derive(Default)]
struct Record {
    said: Mutex<Vec<bool>>,
    failures: Mutex<usize>,
}

#[async_trait]
impl ShortOfDisk for Record {
    async fn short_of_disk(&self, _: NodeId, short: bool) -> anyhow::Result<()> {
        let mut failures = self.failures.lock();
        if *failures > 0 {
            *failures -= 1;
            anyhow::bail!("the connection was closed");
        }
        self.said.lock().push(short);
        Ok(())
    }
}

struct Server {
    disk: Arc<Disk>,
    engine: Arc<Engine>,
    record: Arc<Record>,
    stopped: Arc<StoppedSteps>,
    watch: DiskReserveWatch,
}

/// A server that keeps 15 GiB free of steps.
fn server(engine: Engine) -> Server {
    let (disk, engine, record) = (
        Arc::<Disk>::default(),
        Arc::new(engine),
        Arc::<Record>::default(),
    );
    let stopped = Arc::new(StoppedSteps::default());
    let watch = DiskReserveWatch::new(
        Arc::new(DiskReserve::new(15 * GIB, disk.clone())),
        NodeId(Uuid::from_u128(7)),
        record.clone(),
        engine.clone(),
        stopped.clone(),
    );
    Server {
        disk,
        engine,
        record,
        stopped,
        watch,
    }
}

fn container(id: &str, service: bool, run: &str, holds_gib: u64) -> StepContainer {
    StepContainer {
        id: id.to_string(),
        service,
        run: run.to_string(),
        state: "CHECK".to_string(),
        holds: holds_gib * GIB,
    }
}

fn running(containers: &[StepContainer]) -> Engine {
    Engine {
        running: Mutex::new(containers.to_vec()),
        ..Default::default()
    }
}

#[tokio::test]
async fn a_server_takes_no_step_below_its_reserve_until_some_more_is_free() {
    let mut on = server(running(&[container("a", false, "1", 9)]));
    for available_mib in [20_480, 15_359, 15_361, 16_895, 16_896, 20_480] {
        on.disk.has(available_mib);
        on.watch.look().await;
    }
    assert_eq!(*on.record.said.lock(), vec![false, true, false]);
    assert!(
        on.engine.stopped.lock().is_empty(),
        "the space did not go on falling, so every step went on"
    );
}

#[tokio::test]
async fn what_could_not_be_recorded_is_recorded_at_the_next_look() {
    let mut on = server(Engine::default());
    *on.record.failures.lock() = 1;
    on.disk.has(1_024);
    on.watch.look().await;
    assert!(on.record.said.lock().is_empty());
    on.watch.look().await;
    assert_eq!(*on.record.said.lock(), vec![true]);
}

#[tokio::test]
async fn the_step_that_holds_the_most_is_stopped_when_the_space_goes_on_falling() {
    let mut on = server(running(&[
        container("small", false, "1", 2),
        container("large", false, "2", 6),
    ]));
    on.disk.has(15_000);
    on.watch.look().await;
    on.disk.has(14_900);
    on.watch.look().await;
    assert!(
        on.engine.stopped.lock().is_empty(),
        "100 MiB less is no reason"
    );
    on.disk.has(14_700);
    on.watch.look().await;
    assert_eq!(*on.engine.stopped.lock(), vec!["large".to_string()]);
    assert_eq!(on.stopped.why("small"), None);
    let why = on.stopped.why("large").expect("the step is told why");
    assert_eq!(
        why,
        "aegis: the server this step ran on was low on disk space, so AEGIS stopped the step. \
         Of the steps there, it held the most in its own files, about 6.0 GiB. Something else on \
         that server may have used the space. Run it again, or have it write less."
    );
    // A run's reason keeps the last 500 characters of a step's error.
    assert!(why.len() < 500);

    // What it held is given back first; the next one goes only when the space
    // falls again.
    on.disk.has(14_500);
    on.watch.look().await;
    assert_eq!(on.engine.stopped.lock().len(), 1);
    on.disk.has(14_100);
    on.watch.look().await;
    assert_eq!(on.engine.stopped.lock().len(), 2);
}

#[tokio::test]
async fn a_service_that_holds_the_most_is_stopped_after_the_steps_of_its_state() {
    let mut on = server(running(&[
        container("postgres", true, "1", 8),
        container("its-step", false, "1", 0),
        container("another", false, "2", 3),
    ]));
    for available_mib in [10_240, 5_120] {
        on.disk.has(available_mib);
        on.watch.look().await;
    }
    assert_eq!(
        *on.engine.stopped.lock(),
        vec!["its-step".to_string(), "postgres".to_string()]
    );
    let why = on.stopped.why("its-step").expect("the step is told why");
    assert!(
        why.contains("one of its services held the most in its own files, about 8.0 GiB"),
        "{why}"
    );
}

#[tokio::test]
async fn no_step_is_stopped_for_space_no_step_holds() {
    let mut on = server(running(&[container("a", false, "1", 0)]));
    for available_mib in [10_240, 5_120, 100] {
        on.disk.has(available_mib);
        on.watch.look().await;
    }
    assert!(*on.engine.listed.lock() > 0);
    assert!(on.engine.stopped.lock().is_empty());
}

/// A figure that is missing or cannot be true stops nothing and keeps no step
/// waiting.
#[tokio::test]
async fn an_unmeasured_disk_stops_no_step() {
    let of = |total, available| Some(Space { total, available });
    for figures in [
        [None, None],
        [of(0, 0), of(0, 0)],
        [of(100 * GIB, 101 * GIB), of(GIB, 2 * GIB)],
        // A disk smaller than the reserve would never take a step.
        [of(15 * GIB, 10 * GIB), of(15 * GIB, 5 * GIB)],
    ] {
        let mut on = server(running(&[container("a", false, "1", 9)]));
        for figure in figures {
            *on.disk.0.lock() = figure;
            on.watch.look().await;
        }
        assert_eq!(*on.record.said.lock(), vec![false], "{figures:?}");
        assert_eq!(*on.engine.listed.lock(), 0, "{figures:?}");
    }
}

#[tokio::test]
async fn a_step_that_was_not_stopped_is_not_said_to_be() {
    let mut on = server(Engine {
        refuses: true,
        ..running(&[container("a", false, "1", 9)])
    });
    for available_mib in [10_240, 5_120] {
        on.disk.has(available_mib);
        on.watch.look().await;
    }
    assert_eq!(*on.engine.listed.lock(), 1);
    assert_eq!(on.stopped.why("a"), None);
}

#[test]
fn only_the_last_stopped_steps_are_kept() {
    let stopped = StoppedSteps::default();
    for n in 0..200 {
        stopped.say(&n.to_string(), format!("why {n}"));
    }
    assert_eq!(stopped.why("0"), None);
    assert_eq!(stopped.why("199").as_deref(), Some("why 199"));
    stopped.forget("199");
    assert_eq!(stopped.why("199"), None);
}
