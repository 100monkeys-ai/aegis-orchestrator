// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The price list, read from Stripe once for everybody who asks.
//!
//! Anyone may ask for the prices, and each reading of the list takes several
//! requests to Stripe. So one reading serves everybody for [`Times::fresh`],
//! there is never more than one at a time, and one that failed is not tried
//! again before [`Times::pause`] is over. Until then the last list is given.
//!
//! The list is for showing only: what a person pays comes from Stripe at the
//! checkout.

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::Value;
use tokio::sync::watch;
use tracing::warn;

#[derive(Debug, Clone, Copy)]
pub(crate) struct Times {
    /// How long a list is given without reading it again.
    pub(crate) fresh: Duration,
    /// How long the last list is given while Stripe refuses or is slow.
    pub(crate) kept: Duration,
    /// How long after a failure the next reading waits.
    pub(crate) pause: Duration,
    /// The longest a reading may take.
    pub(crate) reading: Duration,
    /// How long a reading is waited for when there is a list to give instead.
    pub(crate) patience: Duration,
}

impl Default for Times {
    /// Stripe gives an account at least 10,000 reads a month
    /// (<https://docs.stripe.com/rate-limits>). A reading takes about 6
    /// requests, and each of the four servers keeps its own list: every two
    /// hours makes 6 x 12 x 30 x 4 = 8,640 a month.
    fn default() -> Self {
        Self {
            fresh: Duration::from_secs(2 * 3600),
            kept: Duration::from_secs(24 * 3600),
            pause: Duration::from_secs(5 * 60),
            reading: Duration::from_secs(20),
            patience: Duration::from_secs(5),
        }
    }
}

#[derive(Default)]
struct Held {
    /// The last list, and when it was read.
    last: Option<(Value, Instant)>,
    /// When a reading failed, if none has succeeded since.
    failed_at: Option<Instant>,
    /// Closed when the reading under way is over.
    reading: Option<watch::Receiver<()>>,
}

impl Held {
    fn younger_than(&self, limit: Duration) -> Option<Value> {
        let (list, read_at) = self.last.as_ref()?;
        (read_at.elapsed() < limit).then(|| list.clone())
    }
}

/// What somebody who asks gets.
enum Next {
    Given(Option<Value>),
    /// The outcome of the reading under way, waited for so long at most.
    Awaited(watch::Receiver<()>, Duration),
}

pub(crate) struct PriceList {
    times: Times,
    held: Mutex<Held>,
}

impl PriceList {
    pub(crate) fn new(times: Times) -> Self {
        Self {
            times,
            held: Mutex::default(),
        }
    }

    /// The price list. `read` is called only when it is time to read it anew.
    /// `None` when there is no list that may still be given.
    pub(crate) async fn get<F>(self: &Arc<Self>, read: impl FnOnce() -> F) -> Option<Value>
    where
        F: Future<Output = Result<Value, String>> + Send + 'static,
    {
        match self.next(read) {
            Next::Given(list) => list,
            Next::Awaited(mut reading, limit) => {
                // Nothing is ever sent: the wait ends when the reading does.
                let _ = tokio::time::timeout(limit, reading.changed()).await;
                self.held.lock().younger_than(self.times.kept)
            }
        }
    }

    fn next<F>(self: &Arc<Self>, read: impl FnOnce() -> F) -> Next
    where
        F: Future<Output = Result<Value, String>> + Send + 'static,
    {
        let mut held = self.held.lock();
        if let Some(list) = held.younger_than(self.times.fresh) {
            return Next::Given(Some(list));
        }
        let last = held.younger_than(self.times.kept);
        if let Some(reading) = &held.reading {
            return match last {
                Some(list) => Next::Given(Some(list)),
                None => Next::Awaited(reading.clone(), Duration::MAX),
            };
        }
        if held
            .failed_at
            .is_some_and(|at| at.elapsed() < self.times.pause)
        {
            return Next::Given(last);
        }

        let (under_way, reading) = watch::channel(());
        held.reading = Some(reading.clone());
        drop(held);
        let turn = Reading {
            of: self.clone(),
            list: None,
            _under_way: under_way,
        };
        // On its own, so that it goes on when the one who asked is gone.
        tokio::spawn(turn.run(read()));
        let limit = match last {
            Some(_) => self.times.patience,
            None => Duration::MAX,
        };
        Next::Awaited(reading, limit)
    }
}

/// A reading under way. However it ends, dropping it keeps what it brought,
/// lets the next one begin and wakes those who wait.
struct Reading {
    of: Arc<PriceList>,
    list: Option<Value>,
    _under_way: watch::Sender<()>,
}

impl Reading {
    async fn run(mut self, answer: impl Future<Output = Result<Value, String>>) {
        match tokio::time::timeout(self.of.times.reading, answer).await {
            Ok(Ok(list)) => self.list = Some(list),
            Ok(Err(error)) => warn!(%error, "The price list could not be read from Stripe"),
            Err(_) => warn!("Stripe did not give the price list in time"),
        }
    }
}

impl Drop for Reading {
    fn drop(&mut self) {
        let mut held = self.of.held.lock();
        match self.list.take() {
            Some(list) => {
                held.last = Some((list, Instant::now()));
                held.failed_at = None;
            }
            None => held.failed_at = Some(Instant::now()),
        }
        held.reading = None;
    }
}

#[cfg(test)]
#[path = "price_list_tests.rs"]
mod tests;
