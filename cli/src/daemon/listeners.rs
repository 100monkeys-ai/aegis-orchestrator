// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The daemon's gRPC listeners, each in a task of its own
//! (aegis-architecture ITEM-362).
//!
//! Nothing opens one again once it has ended, and the daemon answers
//! `/health` without it, while every call to it fails. So the first that ends
//! stops the daemon as the stop signal does, and the daemon then exits with
//! an error, for whatever supervises it to start it again.

use std::future::Future;
use tokio::sync::watch;
use tracing::error;

#[derive(Clone)]
pub(crate) struct Listeners {
    /// The first listener that ended.
    ended: watch::Sender<Option<&'static str>>,
}

/// Says that its listener has ended when it is dropped: also after a panic.
struct Serving {
    name: &'static str,
    ended: watch::Sender<Option<&'static str>>,
}

impl Drop for Serving {
    fn drop(&mut self) {
        self.ended.send_if_modified(|first| {
            let is_first = first.is_none();
            first.get_or_insert(self.name);
            is_first
        });
    }
}

impl Listeners {
    pub(crate) fn new() -> Self {
        Self {
            ended: watch::Sender::new(None),
        }
    }

    /// Run the listener `name`, which `serving` is meant to do for as long as
    /// the daemon runs.
    pub(crate) fn spawn(
        &self,
        name: &'static str,
        serving: impl Future<Output = ()> + Send + 'static,
    ) {
        let guard = Serving {
            name,
            ended: self.ended.clone(),
        };
        tokio::spawn(async move {
            let _guard = guard;
            serving.await;
        });
    }

    /// The first listener that ended, if one has.
    pub(crate) fn ended(&self) -> Option<&'static str> {
        *self.ended.borrow()
    }

    /// Wait for `signal` or for the first listener that ends.
    pub(crate) async fn stop_signal(&self, signal: impl Future<Output = ()>) {
        let mut seen = self.ended.subscribe();
        // `self` holds the sender, so this ends only with a listener.
        let first = async {
            let _ = seen.wait_for(Option::is_some).await;
        };
        tokio::select! {
            () = signal => {}
            () = first => {
                error!(
                    listener = self.ended().unwrap_or_default(),
                    "A gRPC listener has ended; the daemon stops, to be started again"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Listeners;
    use std::future::{pending, ready};
    use std::time::Duration;

    /// Far more than a task needs to end, and short enough to wait out.
    const SOON: Duration = Duration::from_secs(5);

    #[tokio::test]
    async fn a_listener_that_ends_stops_the_daemon_and_is_named() {
        let listeners = Listeners::new();
        listeners.spawn("one", pending());
        listeners.spawn("two", ready(()));
        tokio::time::timeout(SOON, listeners.stop_signal(pending()))
            .await
            .expect("the daemon goes on without its listener");
        assert_eq!(listeners.ended(), Some("two"));
    }

    /// A panic ends the task without a word from the code in it.
    #[tokio::test]
    async fn a_listener_that_panics_has_ended() {
        let listeners = Listeners::new();
        listeners.spawn("one", async { panic!("the listener's own fault") });
        tokio::time::timeout(SOON, listeners.stop_signal(pending()))
            .await
            .expect("the daemon goes on without its listener");
        assert_eq!(listeners.ended(), Some("one"));
    }

    /// The start goes on for a while after the first listener is up.
    #[tokio::test]
    async fn a_listener_that_ended_before_anybody_waited_still_stops_the_daemon() {
        let listeners = Listeners::new();
        listeners.spawn("one", ready(()));
        while listeners.ended().is_none() {
            tokio::task::yield_now().await;
        }
        tokio::time::timeout(SOON, listeners.stop_signal(pending()))
            .await
            .expect("the end was missed");
    }

    #[tokio::test]
    async fn the_stop_signal_alone_stops_the_daemon_with_no_listener_to_blame() {
        let listeners = Listeners::new();
        listeners.spawn("one", pending());
        listeners.stop_signal(ready(())).await;
        assert_eq!(listeners.ended(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn while_every_listener_serves_the_daemon_goes_on() {
        let listeners = Listeners::new();
        listeners.spawn("one", pending());
        let stopped = tokio::time::timeout(
            Duration::from_secs(3600),
            listeners.stop_signal(pending()),
        );
        assert!(stopped.await.is_err());
    }
}
