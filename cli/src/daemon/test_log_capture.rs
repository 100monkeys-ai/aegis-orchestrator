// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Log capture for tests that search what was logged, isolated from tests
//! running in parallel on other threads.
//!
//! A test installs a formatting subscriber as its thread's default and
//! searches what it wrote. On its own that is not enough: tracing caches each
//! callsite's interest when the callsite is first hit, and while exactly one
//! scoped subscriber is registered in the process, tracing-core (0.1.36,
//! `Dispatchers::rebuilder`) computes that interest from the subscriber of the
//! thread that hit it first. When a test on another thread, with no
//! subscriber, reaches a callsite first, the interest is cached as `never`,
//! and the capturing test never sees that line. The line a test exists to
//! search for is exactly the kind of line a neighbouring test also reaches.
//!
//! [`capture`] keeps a second, silent dispatcher registered for as long as
//! the capture lives. With two registered, tracing-core computes every
//! callsite's interest from all registered subscribers, so a callsite reached
//! first on any thread stays enabled for the capturing one, and each event is
//! still written only by the subscriber of the thread that emits it.

use std::io::Write;
use std::sync::{Arc, Mutex};

use tracing::dispatcher::{DefaultGuard, Dispatch};
use tracing::subscriber::NoSubscriber;

/// Everything logged, at every level, on this thread while it lives.
pub(crate) struct LogCapture {
    written: Written,
    _default: DefaultGuard,
    _second_registered: Dispatch,
}

impl LogCapture {
    /// The text written so far.
    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.written.0.lock().unwrap()).into_owned()
    }
}

/// Start capturing everything this thread logs, at every level, without
/// colour codes.
pub(crate) fn capture() -> LogCapture {
    // Registered first, so the capturing subscriber is never the only one.
    let second_registered = Dispatch::new(NoSubscriber::default());
    let written = Written::default();
    let writer = written.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .finish();
    LogCapture {
        written,
        _default: tracing::subscriber::set_default(subscriber),
        _second_registered: second_registered,
    }
}

#[derive(Clone, Default)]
struct Written(Arc<Mutex<Vec<u8>>>);

impl Write for Written {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The failure this module exists for: a callsite first reached on a thread
/// with no subscriber, while the capturing thread's subscriber is the only
/// one registered, is still captured.
#[test]
fn a_line_first_reached_on_another_thread_is_still_captured() {
    fn the_line() {
        tracing::error!("test_log_capture: the line under test");
    }
    let logs = capture();
    std::thread::spawn(the_line).join().unwrap();
    the_line();
    assert!(
        logs.text()
            .contains("test_log_capture: the line under test"),
        "the line was not captured:\n{}",
        logs.text()
    );
}
