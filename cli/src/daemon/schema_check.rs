// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The check of a value by a schema with a text pattern, in a process of its
//! own.
//!
//! How long a pattern looks at a text is bounded by no count, and a thread that
//! matches cannot be stopped. So a daemon starts its own program again for such
//! a check ([`use_own_process`]): it reads the schema and the value, answers,
//! and ends itself after [`LONGEST`] when it has no answer by then. The value
//! is then refused, not its schema. The process is given nothing of the
//! daemon's environment.
//!
//! It ends itself, so none is left behind by a daemon that stops.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use aegis_orchestrator_core::domain::tenant_schema::{
    check_here, check_patterns_with, check_tenant_value, Unmet,
};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Deserializer, Value};
use tracing::error;

/// The first argument that makes this program answer one check. Only a daemon
/// starts it so.
pub const COMMAND: &str = "schema-check";

/// The first argument that makes this program try such checks out
/// ([`try_out`]).
pub const TRY: &str = "schema-check-try";

/// How long one check may take.
const LONGEST: Duration = Duration::from_secs(10);

/// How many checks [`try_out`] times.
const TIMED: usize = 20;

const TAKES_TOO_LONG: &str =
    "it takes too long to be checked against its schema; send less, or declare simpler patterns";

/// What the process ends with when it took too long, and when it failed.
const TOO_LONG: i32 = 3;
const FAILED: i32 = 1;

/// From now on, do each check by a schema with a text pattern in a process of
/// its own.
pub fn use_own_process() {
    check_patterns_with(|schema, value| check_in(&this_program(), schema, value));
}

/// The running program: on Linux also after its file was replaced.
fn this_program() -> PathBuf {
    let running = PathBuf::from("/proc/self/exe");
    if cfg!(target_os = "linux") {
        return running;
    }
    std::env::current_exe().unwrap_or(running)
}

/// [`check_here`] in a process of `program`, which is this one.
pub fn check_in(program: &Path, schema: &Value, value: &Value) -> Result<(), Unmet> {
    match ask(program, schema, value) {
        Ok(Some(answer)) => answer,
        Ok(None) => Err(Unmet::Value(TAKES_TOO_LONG.to_string())),
        Err(error) => {
            error!(error = %format!("{error:#}"), "A check by a text pattern was not done");
            Err(Unmet::Value(
                "the server could not check it now; try again in a moment".to_string(),
            ))
        }
    }
}

/// The answer of a process of its own; `None` when it took too long.
fn ask(program: &Path, schema: &Value, value: &Value) -> Result<Option<Result<(), Unmet>>> {
    // One after the other, so that neither is nested deeper than it was.
    let mut question = serde_json::to_vec(schema)?;
    question.push(b'\n');
    serde_json::to_writer(&mut question, value)?;
    let mut process = Command::new(program)
        .arg(COMMAND)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("start the process of a check")?;
    // It reads to the end before it answers. The end is where this is dropped.
    let told = match process.stdin.take() {
        Some(mut input) => input.write_all(&question),
        None => Ok(()),
    };
    let ended = process
        .wait_with_output()
        .context("wait for the process of a check")?;
    if ended.status.code() == Some(TOO_LONG) {
        return Ok(None);
    }
    ensure!(
        ended.status.success(),
        "the process of a check ended with {}",
        ended.status
    );
    told.context("tell the process of a check what to check")?;
    let answer = serde_json::from_slice(&ended.stdout).context("read the answer of a check")?;
    Ok(Some(answer))
}

/// Do some checks as a daemon does them, and print how long one takes: a value
/// that fits, one that does not, and a check that has to be ended. The release's
/// pipeline runs this in the image before it publishes it
/// (`scripts/ci/try-image.sh`).
pub fn try_out() -> Result<()> {
    use_own_process();
    let letters = json!({ "pattern": "^[a-z]+$" });
    let (fits, does_not) = (json!("abc"), json!("ABC"));
    // Asked without the daemon's sentence first, so that a failure says why.
    let first = ask(&this_program(), &letters, &fits)?;
    ensure!(
        first == Some(Ok(())),
        "a value that fits is not accepted: {first:?}"
    );

    let mut took = Vec::with_capacity(TIMED);
    for _ in 0..TIMED {
        let begun = Instant::now();
        let answer = check_tenant_value(&letters, &fits);
        took.push(begun.elapsed());
        ensure!(
            answer.is_ok(),
            "a value that fits is not accepted: {answer:?}"
        );
    }
    took.sort();

    let answer = check_tenant_value(&letters, &does_not);
    ensure!(
        answer.is_err() && answer == check_here(&letters, &does_not),
        "a value that does not fit is not refused for that: {answer:?}"
    );

    let begun = Instant::now();
    let answer = check_tenant_value(&json!({ "pattern": slow_pattern() }), &json!("a"));
    let ended = begun.elapsed();
    ensure!(
        answer == Err(Unmet::Value(TAKES_TOO_LONG.to_string())) && ended < LONGEST * 2,
        "a slow check was not ended in time, but after {ended:?}: {answer:?}"
    );

    println!(
        "one check: median {:.1} ms, longest {:.1} ms, of {TIMED}; a slow one was ended after \
         {:.1} s",
        took[TIMED / 2].as_secs_f64() * 1000.0,
        took[TIMED - 1].as_secs_f64() * 1000.0,
        ended.as_secs_f64()
    );
    Ok(())
}

/// A pattern that takes far longer than [`LONGEST`].
fn slow_pattern() -> String {
    (0..5).fold("(?=a)(?=a)".to_string(), |inner, _| {
        format!("(?:{inner}){{1000}}")
    })
}

/// Answer the one check that standard input asks for, and end this process.
pub fn answer() -> ! {
    std::thread::spawn(|| {
        std::thread::sleep(LONGEST);
        std::process::exit(TOO_LONG);
    });
    std::process::exit(if answer_once().is_ok() { 0 } else { FAILED })
}

fn answer_once() -> Result<()> {
    let mut question = Vec::new();
    std::io::stdin().lock().read_to_end(&mut question)?;
    let mut parts = Deserializer::from_slice(&question).into_iter::<Value>();
    let schema = parts.next().context("no schema")??;
    let value = parts.next().context("no value")??;
    let answer = serde_json::to_vec(&check_here(&schema, &value))?;
    let mut output = std::io::stdout().lock();
    output.write_all(&answer)?;
    output.flush()?;
    Ok(())
}
