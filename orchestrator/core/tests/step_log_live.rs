// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a run's container step prints is kept while it runs, and read by
//! position (AEGIS ADR-050 E5; zaru ITEM-2054): the first line is there
//! before the step ends, a secret never is, a reader resumes where it
//! stopped, and a store that fails never fails the step.

use aegis_orchestrator_core::application::run_container_step::{
    RunContainerStepInput, RunContainerStepUseCase, StepNetworks,
};
use aegis_orchestrator_core::domain::agent::ImagePullPolicy;
use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::network_policy::NetworkPolicy;
use aegis_orchestrator_core::domain::repository::RepositoryError;
use aegis_orchestrator_core::domain::runtime::{
    ContainerStepConfig, ContainerStepError, ContainerStepResult, ContainerStepRunner, RunEndpoint,
};
use aegis_orchestrator_core::domain::step_log::{
    page, Begun, LogBatch, LogPiece, LogRead, LogStream, NewTry, Server, StepLogs, StepPhase,
    TryRecord, KEPT_FIRST, KEPT_LAST,
};
use aegis_orchestrator_core::domain::step_output::{KeptOutput, StreamCapture};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::StateName;
use aegis_orchestrator_core::domain::workspace_secrets::SecretRef;
use aegis_orchestrator_core::infrastructure::repositories::postgres_step_logs::InMemoryStepLogs;
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use uuid::Uuid;

struct OneNetwork;

#[async_trait]
impl StepNetworks for OneNetwork {
    async fn place_step(
        &self,
        _run: Uuid,
        _tenant_id: &TenantId,
        _state: &StateName,
        _declared: &NetworkPolicy,
    ) -> Result<RunEndpoint, String> {
        Ok(RunEndpoint {
            network: "aegis-run-test".to_string(),
            address: std::net::Ipv4Addr::new(10, 89, 0, 3),
            nal_address: std::net::Ipv4Addr::new(10, 89, 0, 2),
        })
    }

    async fn release_step(&self, _run: Uuid, _endpoint: &RunEndpoint) {}
}

/// A step that prints `first`, waits until it is told to go on, and prints
/// `then`. Its first `failures` tries end without a result.
struct Printer {
    first: Vec<Vec<u8>>,
    then: Vec<u8>,
    go_on: Arc<Notify>,
    exit_code: i32,
    failures: Mutex<u32>,
}

impl Printer {
    fn of(first: &[&[u8]], then: &[u8]) -> Self {
        Self {
            first: first.iter().map(|piece| piece.to_vec()).collect(),
            then: then.to_vec(),
            go_on: Arc::new(Notify::new()),
            exit_code: 0,
            failures: Mutex::new(0),
        }
    }
}

#[async_trait]
impl ContainerStepRunner for Printer {
    async fn run_step(
        &self,
        config: ContainerStepConfig,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        let live = config.output.live.clone();
        if let Some(live) = &live {
            live.container("c0ffee");
        }
        let mut stdout = StreamCapture::of(&config.output, LogStream::Stdout);
        for piece in &self.first {
            stdout.take(piece);
        }
        let fails = {
            let mut failures = self.failures.lock().unwrap();
            let fails = *failures > 0;
            *failures = failures.saturating_sub(1);
            fails
        };
        if fails {
            return Err(ContainerStepError::DockerError(
                "the engine went away".into(),
            ));
        }
        self.go_on.notified().await;
        stdout.take(&self.then);
        Ok(ContainerStepResult {
            exit_code: self.exit_code,
            stdout: stdout.finish().text,
            stderr: String::new(),
            duration_ms: 1,
            collected: Vec::new(),
        })
    }
}

fn tenant() -> TenantId {
    TenantId::new("u-reader").unwrap()
}

fn input(run: Uuid, max_attempts: u32) -> RunContainerStepInput {
    RunContainerStepInput {
        execution_id: ExecutionId(run),
        state_name: StateName::new("TEST").unwrap(),
        name: "test".to_string(),
        image: "node:24".to_string(),
        image_pull_policy: ImagePullPolicy::IfNotPresent,
        command: vec!["true".to_string()],
        env: HashMap::new(),
        workdir: None,
        volumes: Vec::new(),
        resources: None,
        registry_credentials: None,
        max_attempts,
        shell: false,
        read_only_root_filesystem: false,
        run_as_user: None,
        network: NetworkPolicy::deny_all(),
        workflow_execution_id: Some(run),
        tenant_id: tenant(),
        cache: None,
        artifacts: None,
    }
}

fn server() -> Server {
    Server {
        id: "node-2-id".to_string(),
        name: "aegis-node-2".to_string(),
    }
}

fn use_case(runner: Arc<Printer>, logs: Arc<dyn StepLogs>) -> Arc<RunContainerStepUseCase> {
    let use_case = RunContainerStepUseCase::new(runner);
    use_case.set_step_networks(Arc::new(OneNetwork));
    use_case.set_step_logs(logs, server());
    Arc::new(use_case)
}

/// The one step's tries, once `ready` of them holds.
async fn tries_once(
    logs: &dyn StepLogs,
    run: Uuid,
    ready: impl Fn(&[TryRecord]) -> bool,
) -> Vec<TryRecord> {
    for _ in 0..100 {
        let tries = logs.tries_of(&tenant(), run).await.unwrap();
        if ready(&tries) {
            return tries;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("not within 5 s: {:?}", logs.tries_of(&tenant(), run).await);
}

async fn read(logs: &dyn StepLogs, run: Uuid, log: Uuid, from: u64) -> LogRead {
    let kept = logs.find(&tenant(), run, log).await.unwrap().unwrap();
    let pieces = logs.pieces(log, from, 1 << 20).await.unwrap();
    page(&kept, false, from, pieces, 1 << 20)
}

fn printed(read: &LogRead) -> String {
    read.pieces
        .iter()
        .filter(|piece| piece.stream != LogStream::Aegis)
        .map(|piece| piece.text.as_str())
        .collect()
}

#[tokio::test]
async fn a_reader_has_the_first_line_before_the_step_ends_and_goes_on_from_there() {
    let run = Uuid::new_v4();
    let logs: Arc<dyn StepLogs> = Arc::new(InMemoryStepLogs::default());
    let printer = Arc::new(Printer::of(&[b"first line\n"], b"second line\n"));
    let go_on = printer.go_on.clone();
    let steps = use_case(printer, logs.clone());
    let step = tokio::spawn(async move { steps.run(input(run, 1)).await });

    let tries = tries_once(logs.as_ref(), run, |tries| {
        tries.first().is_some_and(|t| t.written > 40)
    })
    .await;
    let running = &tries[0];
    assert!(!step.is_finished());
    assert_eq!(running.server, server());
    assert_eq!(running.container_id.as_deref(), Some("c0ffee"));
    assert_eq!(running.phase, StepPhase::Running);
    assert_eq!((running.attempt, running.ended_at), (1, None));
    let first = read(logs.as_ref(), run, running.log, 0).await;
    assert_eq!(printed(&first), "first line\n");
    assert!(
        first.pieces[0].text.contains("aegis-node-2"),
        "AEGIS's own line names the server: {first:?}"
    );
    assert!(!first.ended);

    go_on.notify_one();
    assert_eq!(step.await.unwrap().unwrap().exit_code, 0);
    let ended = logs
        .find(&tenant(), run, running.log)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ended.exit_code, Some(0));
    assert!(ended.ended_at.is_some());
    let rest = read(logs.as_ref(), run, running.log, first.next).await;
    assert_eq!(printed(&rest), "second line\n");
    assert!(rest.ended);
    assert_eq!(rest.next, ended.written);
}

#[tokio::test]
async fn a_secret_split_over_two_pieces_is_never_told() {
    #[derive(Default)]
    struct Told(Mutex<String>);
    impl aegis_orchestrator_core::domain::step_log::LiveOutput for Told {
        fn text(&self, _stream: LogStream, text: &str) {
            self.0.lock().unwrap().push_str(text);
        }
        fn begins_again(&self) {}
        fn phase(&self, _phase: StepPhase) {}
        fn container(&self, _id: &str) {}
    }
    let output = b"key S3CR3T-VALUE, and again S3CR3T-VALUE\n";
    for size in 1..=output.len() {
        let told = Arc::new(Told::default());
        let keep = KeptOutput::of_a_run_step(HashMap::from([(
            SecretRef::parse("ci#token").unwrap(),
            "S3CR3T-VALUE".to_string(),
        )]))
        .told_to(told.clone());
        let mut stream = StreamCapture::of(&keep, LogStream::Stdout);
        for piece in output.chunks(size) {
            stream.take(piece);
            let so_far = told.0.lock().unwrap().clone();
            assert!(!so_far.contains("S3C"), "pieces of {size}: {so_far}");
        }
        let kept = stream.finish().text;
        assert_eq!(*told.0.lock().unwrap(), kept, "pieces of {size}");
        assert!(kept.contains("ci#token"), "{kept}");
    }
}

#[tokio::test]
async fn a_retry_is_a_try_of_its_own_and_the_first_says_why_it_ended() {
    let run = Uuid::new_v4();
    let logs: Arc<dyn StepLogs> = Arc::new(InMemoryStepLogs::default());
    let printer = Printer::of(&[b"line\n"], b"");
    *printer.failures.lock().unwrap() = 1;
    printer.go_on.notify_one();
    let steps = use_case(Arc::new(printer), logs.clone());

    let output = steps.run(input(run, 2)).await.unwrap();

    assert_eq!(output.attempts, 2);
    let tries = logs.tries_of(&tenant(), run).await.unwrap();
    assert_eq!(tries.len(), 2, "{tries:?}");
    assert_eq!((tries[0].attempt, tries[1].attempt), (1, 2));
    assert_ne!(tries[0].log, tries[1].log);
    let why = tries[0].error.as_deref().unwrap_or_default();
    assert!(why.contains("the engine went away"), "{why}");
    assert_eq!((tries[0].exit_code, tries[1].exit_code), (None, Some(0)));
}

#[tokio::test]
async fn a_step_whose_caller_goes_away_does_not_read_as_running() {
    let run = Uuid::new_v4();
    let logs: Arc<dyn StepLogs> = Arc::new(InMemoryStepLogs::default());
    let steps = use_case(Arc::new(Printer::of(&[b"line\n"], b"")), logs.clone());
    let step = tokio::spawn(async move { steps.run(input(run, 1)).await });
    tries_once(logs.as_ref(), run, |tries| !tries.is_empty()).await;

    step.abort();

    let tries = tries_once(logs.as_ref(), run, |tries| tries[0].ended_at.is_some()).await;
    assert!(tries[0].error.is_some());
}

/// A cancelled run drops the call that waits for its step. What the step
/// printed until then is kept, and its reader is told that nothing follows.
#[tokio::test]
async fn what_a_cancelled_step_printed_is_still_read() {
    let run = Uuid::new_v4();
    let logs: Arc<dyn StepLogs> = Arc::new(InMemoryStepLogs::default());
    let steps = use_case(
        Arc::new(Printer::of(&[b"compiling\n", b"testing\n"], b"never\n")),
        logs.clone(),
    );
    let step = tokio::spawn(async move { steps.run(input(run, 1)).await });
    tries_once(logs.as_ref(), run, |tries| {
        tries.first().is_some_and(|t| t.container_id.is_some())
    })
    .await;

    step.abort();

    let tries = tries_once(logs.as_ref(), run, |tries| tries[0].ended_at.is_some()).await;
    let left = read(logs.as_ref(), run, tries[0].log, 0).await;
    assert_eq!(printed(&left), "compiling\ntesting\n");
    assert!(left.ended);
    assert_eq!(tries[0].exit_code, None);
}

/// Another workspace is answered as for a run that does not exist.
#[tokio::test]
async fn another_workspace_finds_neither_the_step_nor_its_log() {
    let run = Uuid::new_v4();
    let logs: Arc<dyn StepLogs> = Arc::new(InMemoryStepLogs::default());
    let printer = Printer::of(&[b"line\n"], b"");
    printer.go_on.notify_one();
    let steps = use_case(Arc::new(printer), logs.clone());
    steps.run(input(run, 1)).await.unwrap();
    let log = logs.tries_of(&tenant(), run).await.unwrap()[0].log;

    let other = TenantId::new("u-other").unwrap();
    assert!(logs.tries_of(&other, run).await.unwrap().is_empty());
    assert!(logs.find(&other, run, log).await.unwrap().is_none());
    assert!(logs
        .find(&tenant(), Uuid::new_v4(), log)
        .await
        .unwrap()
        .is_none());
}

/// A store that never answers, or answers with an error.
struct Broken;

#[async_trait]
impl StepLogs for Broken {
    async fn begin(&self, _new: &NewTry) -> Result<Begun, RepositoryError> {
        Ok(Begun {
            log: Uuid::new_v4(),
            visit: 1,
            attempt: 1,
            written: 0,
            stdout: 0,
            stderr: 0,
        })
    }
    async fn write(&self, _log: Uuid, _batch: &LogBatch) -> Result<bool, RepositoryError> {
        Err(RepositoryError::Database("the database is down".into()))
    }
    async fn tries_of(
        &self,
        _tenant: &TenantId,
        _execution: Uuid,
    ) -> Result<Vec<TryRecord>, RepositoryError> {
        Err(RepositoryError::Database("the database is down".into()))
    }
    async fn find(
        &self,
        _tenant: &TenantId,
        _execution: Uuid,
        _log: Uuid,
    ) -> Result<Option<TryRecord>, RepositoryError> {
        Err(RepositoryError::Database("the database is down".into()))
    }
    async fn pieces(
        &self,
        _log: Uuid,
        _from: u64,
        _most: usize,
    ) -> Result<Vec<LogPiece>, RepositoryError> {
        Err(RepositoryError::Database("the database is down".into()))
    }
    async fn sweep(&self, _now: chrono::DateTime<chrono::Utc>) -> Result<u64, RepositoryError> {
        Err(RepositoryError::Database("the database is down".into()))
    }
}

#[tokio::test]
async fn a_store_that_fails_costs_the_output_and_never_the_step() {
    let printer = Printer::of(&[b"line\n"], b"last\n");
    printer.go_on.notify_one();
    let steps = use_case(Arc::new(printer), Arc::new(Broken));

    let output = tokio::time::timeout(Duration::from_secs(20), steps.run(input(Uuid::new_v4(), 1)))
        .await
        .expect("the step ends although its log cannot be kept")
        .unwrap();

    assert_eq!(output.stdout, "line\nlast\n");
}

fn piece(at: u64, text: &str) -> LogPiece {
    LogPiece {
        at,
        stream: LogStream::Stdout,
        time: chrono::Utc::now(),
        text: text.to_string(),
    }
}

/// A try that has written `written` bytes, and has ended or not.
async fn a_try(written: u64, ended: bool) -> TryRecord {
    let logs = InMemoryStepLogs::default();
    let run = Uuid::new_v4();
    let new = NewTry {
        execution_id: run,
        tenant_id: tenant(),
        state_name: "TEST".into(),
        step_name: "test".into(),
        call: None,
        taken_over: false,
        server: server(),
        image: "node:24".into(),
        cpu_millis: None,
        memory: None,
    };
    logs.begin(&new).await.unwrap();
    let mut kept = logs.tries_of(&tenant(), run).await.unwrap().remove(0);
    kept.written = written;
    kept.ended_at = ended.then(chrono::Utc::now);
    kept
}

#[tokio::test]
async fn an_answer_stops_at_a_gap_and_the_next_one_names_it() {
    let ended = a_try(20, true).await;
    let kept = || vec![piece(0, "12345"), piece(15, "67890")];

    let first = page(&ended, false, 0, kept(), 100);
    assert_eq!((first.pieces.len(), first.next, first.ended), (1, 5, false));
    assert!(first.left_out.is_none());

    let second = page(&ended, false, first.next, vec![piece(15, "67890")], 100);
    let gap = second.left_out.as_ref().expect("the gap");
    assert_eq!((gap.at, gap.bytes), (5, 10));
    assert_eq!((second.next, second.ended), (20, true));
}

#[tokio::test]
async fn an_answer_is_bounded_and_never_empty_while_there_is_more() {
    let ended = a_try(10, true).await;
    let read = page(
        &ended,
        false,
        0,
        vec![piece(0, "12345"), piece(5, "67890")],
        3,
    );
    assert_eq!((read.pieces.len(), read.next, read.ended), (1, 5, false));
}

#[tokio::test]
async fn a_step_that_was_never_closed_ends_with_its_run() {
    let left = a_try(5, false).await;
    assert!(!page(&left, false, 5, Vec::new(), 100).ended);
    assert!(page(&left, true, 5, Vec::new(), 100).ended);
}

/// A node without a database keeps a fixed number of a log's pieces too.
#[tokio::test]
async fn a_log_of_many_short_pieces_keeps_its_first_and_its_last() {
    const EACH_END: u64 = 32 * 1024;
    let logs = InMemoryStepLogs::default();
    let run = Uuid::new_v4();
    let new = NewTry {
        execution_id: run,
        tenant_id: tenant(),
        state_name: "TEST".into(),
        step_name: "test".into(),
        call: None,
        taken_over: false,
        server: server(),
        image: "node:24".into(),
        cpu_millis: None,
        memory: None,
    };
    let log = logs.begin(&new).await.unwrap().log;
    let total = 100_000;
    let batch = LogBatch {
        pieces: (0..total).map(|at| piece(at, "x")).collect(),
        written: total,
        stdout: total,
        ..Default::default()
    };
    // Its answer was lost and it is sent again.
    for _ in 0..2 {
        assert!(logs.write(log, &batch).await.unwrap());
        let pieces = logs.pieces(log, 0, usize::MAX).await.unwrap();
        assert_eq!(pieces.len() as u64, 2 * EACH_END);
        assert_eq!(pieces[EACH_END as usize - 1].at, EACH_END - 1);
        assert_eq!(pieces[EACH_END as usize].at, total - EACH_END);
        let kept = logs.find(&tenant(), run, log).await.unwrap().unwrap();
        assert_eq!((kept.written, kept.left_out), (total, total - 2 * EACH_END));
    }
}

/// A step that prints far more than is kept: both ends are there, the gap
/// says what is not, and the step never waits for the store.
#[tokio::test]
async fn a_long_output_keeps_its_first_and_its_last_bytes() {
    let run = Uuid::new_v4();
    let logs: Arc<dyn StepLogs> = Arc::new(InMemoryStepLogs::default());
    let line = [b'x'; 1023]
        .iter()
        .chain(b"\n")
        .copied()
        .collect::<Vec<_>>();
    let mut output = b"FIRST\n".to_vec();
    for _ in 0..3 * (KEPT_FIRST + KEPT_LAST) / 1024 {
        output.extend_from_slice(&line);
    }
    output.extend_from_slice(b"LAST\n");
    let pieces: Vec<&[u8]> = output.chunks(32 * 1024).collect();
    let printer = Printer::of(&pieces, b"");
    printer.go_on.notify_one();
    let steps = use_case(Arc::new(printer), logs.clone());
    steps.run(input(run, 1)).await.unwrap();

    let kept = logs.tries_of(&tenant(), run).await.unwrap().remove(0);
    let (mut from, mut text, mut left_out) = (0, String::new(), 0);
    loop {
        let read = read(logs.as_ref(), run, kept.log, from).await;
        assert!(read.next > from || read.ended);
        text.push_str(&printed(&read));
        left_out += read.left_out.as_ref().map_or(0, |gap| gap.bytes);
        from = read.next;
        if read.ended {
            break;
        }
    }
    assert!(text.starts_with("FIRST\n"));
    assert!(text.ends_with("LAST\n"));
    assert_eq!(left_out, kept.left_out);
    assert!(left_out > 0);
    assert!(text.len() as u64 <= KEPT_FIRST + KEPT_LAST + 256 * 1024);
}
