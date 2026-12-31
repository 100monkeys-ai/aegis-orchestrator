// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Whether this host can run an agent or a workflow step (ADR-152 D9.2;
//! aegis-architecture ITEM-362).
//!
//! Each runs in a container, whose volumes the host's FUSE daemon mounts. The
//! daemon answers its own port without either, so a host that has lost one
//! looks well while every run sent to it fails. So does one whose file service
//! has left the socket the FUSE daemon calls it on (ADR-107). All are the
//! host's own and shared with no other, so their loss takes this node, and
//! only it, out of the balancer, and whoever gives this node containers to run
//! is told ([`RunHost::telling`]).

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use aegis_orchestrator_core::presentation::grpc::health::{readiness_check, ReadinessCheck};
use tokio::time::MissedTickBehavior;
use tracing::{error, info, warn};

/// How often each part is asked.
const ROUND_EVERY: Duration = Duration::from_secs(10);
/// How long one answer may take.
const ANSWER_WITHIN: Duration = Duration::from_secs(5);
/// How many answers must be missing, one after the other, before the part
/// counts as lost: longer than either takes to restart.
const ROUNDS_TO_JUDGE: u32 = 3;
/// 1 while the part `part` of this host answers, 0 once it counts as lost.
const PART_UP_METRIC: &str = "aegis_run_host_part_up";

struct Part {
    name: &'static str,
    /// What `/health/ready` says once it is lost.
    lost: &'static str,
    answers: ReadinessCheck,
    /// Answers missing in a row.
    missed: AtomicU32,
}

/// Tells whoever gives this host containers whether it can run them.
type Tell =
    Box<dyn Fn(bool) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>> + Send + Sync>;

/// The parts of this host that a run needs.
pub(crate) struct RunHost {
    parts: Vec<Part>,
    answer_within: Duration,
    tell: Option<Tell>,
    /// What was told last; a host is taken to run containers until then.
    told: AtomicBool,
}

impl RunHost {
    /// `fuse`: the host's FUSE daemon, `None` when the daemon uses none.
    pub(crate) fn new(podman: ReadinessCheck, fuse: Option<ReadinessCheck>) -> Self {
        let part = |name, lost, answers| Part {
            name,
            lost,
            answers,
            missed: AtomicU32::new(0),
        };
        let mut parts = vec![part("podman", "podman_unreachable", podman)];
        parts.extend(fuse.map(|fuse| part("fuse", "fuse_daemon_unreachable", fuse)));
        Self {
            parts,
            answer_within: ANSWER_WITHIN,
            tell: None,
            told: AtomicBool::new(true),
        }
    }

    /// `tell` is given `false` when this host can run no container any more
    /// and `true` when it can again, and is asked again while it fails.
    pub(crate) fn telling<F>(mut self, tell: impl Fn(bool) -> F + Send + Sync + 'static) -> Self
    where
        F: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        self.tell = Some(Box::new(move |runs| Box::pin(tell(runs))));
        self
    }

    /// `socket`: where this daemon serves its file service to the FUSE daemon,
    /// `None` when it does so on its port alone.
    pub(crate) fn with_file_service(mut self, socket: Option<PathBuf>) -> Self {
        self.parts.extend(socket.map(|path| Part {
            name: "file_service",
            lost: "file_service_unreachable",
            answers: readiness_check(move || {
                let path = path.clone();
                async move { tokio::net::UnixStream::connect(path).await.is_ok() }
            }),
            missed: AtomicU32::new(0),
        }));
        self
    }

    /// Ask every part once.
    async fn round(&self) {
        for part in &self.parts {
            let answered = tokio::time::timeout(self.answer_within, (part.answers)())
                .await
                .unwrap_or(false);
            let before = part.missed.load(Ordering::Relaxed);
            let missed = if answered {
                0
            } else {
                before.saturating_add(1)
            };
            part.missed.store(missed, Ordering::Relaxed);
            if answered && before >= ROUNDS_TO_JUDGE {
                info!(part = part.name, "this host can run containers again");
            } else if missed == ROUNDS_TO_JUDGE {
                error!(
                    part = part.name,
                    "this host cannot run agents or workflow steps: it does not answer"
                );
            }
            let up = missed < ROUNDS_TO_JUDGE;
            metrics::gauge!(PART_UP_METRIC, "part" => part.name).set(if up { 1.0 } else { 0.0 });
        }
        self.tell_a_change().await;
    }

    async fn tell_a_change(&self) {
        let Some(tell) = &self.tell else { return };
        let runs = self.unfit().is_none();
        if runs == self.told.load(Ordering::Relaxed) {
            return;
        }
        let failure = match tokio::time::timeout(self.answer_within, tell(runs)).await {
            Ok(Ok(())) => {
                self.told.store(runs, Ordering::Relaxed);
                return;
            }
            Ok(Err(e)) => format!("{e:#}"),
            Err(_) => "no answer in time".to_string(),
        };
        warn!(
            runs,
            error = failure,
            "whether this host can run containers was not recorded; it is tried again"
        );
    }

    /// Why no run can start on this host, if so.
    pub(crate) fn unfit(&self) -> Option<&'static str> {
        self.parts
            .iter()
            .find(|part| part.missed.load(Ordering::Relaxed) >= ROUNDS_TO_JUDGE)
            .map(|part| part.lost)
    }

    /// A host whose Podman has been lost.
    #[cfg(test)]
    pub(crate) async fn without_podman() -> Self {
        let host = Self::new(readiness_check(|| async { false }), None);
        for _ in 0..ROUNDS_TO_JUDGE {
            host.round().await;
        }
        host
    }

    /// Ask every part from now on, for as long as the daemon runs.
    pub(crate) fn spawn(self: Arc<Self>) {
        tokio::spawn(async move {
            let mut every = tokio::time::interval(ROUND_EVERY);
            every.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                every.tick().await;
                self.round().await;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{RunHost, ROUNDS_TO_JUDGE};
    use aegis_orchestrator_core::presentation::grpc::health::{readiness_check, ReadinessCheck};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// A part whose answer the test sets.
    fn part(answers: &Arc<AtomicBool>) -> ReadinessCheck {
        let answers = answers.clone();
        readiness_check(move || {
            let answers = answers.clone();
            async move { answers.load(Ordering::Relaxed) }
        })
    }

    async fn rounds(host: &RunHost, count: u32) {
        for _ in 0..count {
            host.round().await;
        }
    }

    /// ADR-152 D9.2: a host that cannot reach Podman runs nothing, though the
    /// daemon on it answers. One missed answer is no loss, and the first good
    /// one ends it.
    #[tokio::test]
    async fn a_lost_engine_makes_the_host_unfit_and_the_first_answer_ends_it() {
        let podman = Arc::new(AtomicBool::new(true));
        let host = RunHost::new(part(&podman), None);
        rounds(&host, ROUNDS_TO_JUDGE).await;
        assert_eq!(host.unfit(), None);

        podman.store(false, Ordering::Relaxed);
        rounds(&host, ROUNDS_TO_JUDGE - 1).await;
        assert_eq!(host.unfit(), None, "judged too soon");
        rounds(&host, 1).await;
        assert_eq!(host.unfit(), Some("podman_unreachable"));

        podman.store(true, Ordering::Relaxed);
        rounds(&host, 1).await;
        assert_eq!(host.unfit(), None);
    }

    #[tokio::test]
    async fn misses_that_do_not_follow_each_other_are_no_loss() {
        let podman = Arc::new(AtomicBool::new(true));
        let host = RunHost::new(part(&podman), None);
        for _ in 0..ROUNDS_TO_JUDGE {
            podman.store(false, Ordering::Relaxed);
            rounds(&host, ROUNDS_TO_JUDGE - 1).await;
            podman.store(true, Ordering::Relaxed);
            rounds(&host, 1).await;
        }
        assert_eq!(host.unfit(), None);
    }

    #[tokio::test]
    async fn a_lost_fuse_daemon_makes_the_host_unfit() {
        let (podman, fuse) = (
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(false)),
        );
        let host = RunHost::new(part(&podman), Some(part(&fuse)));
        rounds(&host, ROUNDS_TO_JUDGE).await;
        assert_eq!(host.unfit(), Some("fuse_daemon_unreachable"));
    }

    /// The socket's file outlives the service that made it.
    #[tokio::test]
    async fn a_file_service_that_left_its_socket_makes_the_host_unfit() {
        let podman = Arc::new(AtomicBool::new(true));
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("core.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let host = RunHost::new(part(&podman), None).with_file_service(Some(path.clone()));
        rounds(&host, ROUNDS_TO_JUDGE).await;
        assert_eq!(host.unfit(), None);

        drop(listener);
        assert!(path.exists());
        rounds(&host, ROUNDS_TO_JUDGE).await;
        assert_eq!(host.unfit(), Some("file_service_unreachable"));
    }

    /// Whoever sends this host its work is told once for each change, and
    /// again while it could not be told.
    #[tokio::test]
    async fn whoever_gives_the_host_work_is_told_when_it_cannot_take_it_and_when_it_can() {
        let podman = Arc::new(AtomicBool::new(true));
        let heard = Arc::new(Mutex::new(Vec::new()));
        let fails = Arc::new(AtomicBool::new(false));
        let host = {
            let (heard, fails) = (heard.clone(), fails.clone());
            RunHost::new(part(&podman), None).telling(move |runs| {
                let (heard, fails) = (heard.clone(), fails.clone());
                async move {
                    anyhow::ensure!(!fails.load(Ordering::Relaxed), "the database is away");
                    heard.lock().unwrap().push(runs);
                    Ok(())
                }
            })
        };
        rounds(&host, ROUNDS_TO_JUDGE).await;
        assert!(heard.lock().unwrap().is_empty(), "nothing changed");

        podman.store(false, Ordering::Relaxed);
        fails.store(true, Ordering::Relaxed);
        rounds(&host, ROUNDS_TO_JUDGE).await;
        assert!(heard.lock().unwrap().is_empty());
        fails.store(false, Ordering::Relaxed);
        rounds(&host, 3).await;
        assert_eq!(*heard.lock().unwrap(), [false]);

        podman.store(true, Ordering::Relaxed);
        rounds(&host, 3).await;
        assert_eq!(*heard.lock().unwrap(), [false, true]);
    }

    /// A wedged engine takes the connection and never answers.
    #[tokio::test]
    async fn a_part_that_hangs_has_not_answered() {
        let mut host = RunHost::new(readiness_check(std::future::pending::<bool>), None);
        host.answer_within = Duration::from_millis(5);
        rounds(&host, ROUNDS_TO_JUDGE).await;
        assert_eq!(host.unfit(), Some("podman_unreachable"));
    }
}
