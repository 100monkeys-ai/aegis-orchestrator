// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The workload identity's rate limits (AEGIS ADR-164 W10)
//!
//! `governor` token buckets, in memory on each node, so across a cluster of
//! N members the effective ceilings are up to N times these:
//!
//! - exchanges per tenant: 60 a minute, a burst of 10;
//! - exchanges per issuer (`iss`, across every tenant trusting it): 600 a
//!   minute;
//! - refusals per client address: 20 a minute. The address is the one core
//!   can trust ([`crate::domain::client_address`]), an IPv6 address counted
//!   with its /64 network; an address over its
//!   budget is answered `rate_limited` without its request being read, for
//!   the time one refusal takes to come back (3 s);
//! - calls per issued machine token (reads, and later attests): 30 a
//!   minute, keyed on the token's `jti`.
//!
//! These are fixed keys a request carries, not the tenant policies the
//! `RateLimitResourceType`s resolve through the policy hierarchy, so they
//! are kept apart from them.

use std::net::IpAddr;
use std::num::NonZeroU32;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use governor::{DefaultKeyedRateLimiter, Quota, RateLimiter};

use crate::domain::client_address::counted_as;

pub const EXCHANGES_PER_TENANT_PER_MINUTE: u32 = 60;
pub const EXCHANGE_BURST_PER_TENANT: u32 = 10;
pub const EXCHANGES_PER_ISSUER_PER_MINUTE: u32 = 600;
pub const REFUSALS_PER_CLIENT_PER_MINUTE: u32 = 20;
pub const CALLS_PER_MACHINE_TOKEN_PER_MINUTE: u32 = 30;
/// How long an address over its refusal budget is answered up front.
pub const REFUSAL_HOLD: Duration = Duration::from_secs(60 / REFUSALS_PER_CLIENT_PER_MINUTE as u64);

/// The most keys a limiter holds before idle ones are dropped.
const MAX_KEYS: usize = 10_000;

fn nz(n: u32) -> NonZeroU32 {
    NonZeroU32::new(n).unwrap_or(NonZeroU32::MIN)
}

/// The exchange's limiters.
pub struct ExchangeRateLimits {
    tenants: DefaultKeyedRateLimiter<String>,
    issuers: DefaultKeyedRateLimiter<String>,
    refusals: DefaultKeyedRateLimiter<IpAddr>,
    held: DashMap<IpAddr, Instant>,
}

impl Default for ExchangeRateLimits {
    fn default() -> Self {
        Self::new()
    }
}

fn trim<K: std::hash::Hash + Eq + Clone>(limiter: &DefaultKeyedRateLimiter<K>) {
    if limiter.len() > MAX_KEYS {
        limiter.retain_recent();
    }
}

impl ExchangeRateLimits {
    pub fn new() -> Self {
        Self {
            tenants: RateLimiter::keyed(
                Quota::per_minute(nz(EXCHANGES_PER_TENANT_PER_MINUTE))
                    .allow_burst(nz(EXCHANGE_BURST_PER_TENANT)),
            ),
            issuers: RateLimiter::keyed(Quota::per_minute(nz(EXCHANGES_PER_ISSUER_PER_MINUTE))),
            refusals: RateLimiter::keyed(Quota::per_minute(nz(REFUSALS_PER_CLIENT_PER_MINUTE))),
            held: DashMap::new(),
        }
    }

    /// Whether `client` has spent its refusal budget and is answered
    /// `rate_limited` before its request is read.
    pub fn client_held(&self, client: IpAddr) -> bool {
        let client = counted_as(client);
        match self.held.get(&client).map(|until| *until) {
            Some(until) if until > Instant::now() => true,
            Some(_) => {
                self.held.remove(&client);
                false
            }
            None => false,
        }
    }

    /// Count one refusal against `client`. `false` when its budget was
    /// already spent: this refusal is answered `rate_limited` instead.
    pub fn record_refusal(&self, client: IpAddr) -> bool {
        let client = counted_as(client);
        trim(&self.refusals);
        if self.refusals.check_key(&client).is_ok() {
            return true;
        }
        if self.held.len() > MAX_KEYS {
            let now = Instant::now();
            self.held.retain(|_, until| *until > now);
        }
        self.held.insert(client, Instant::now() + REFUSAL_HOLD);
        false
    }

    /// Take one exchange from `tenant`'s and the issuer `iss`'s buckets.
    /// `false` when either is empty.
    pub fn admit_exchange(&self, tenant: &str, iss: &str) -> bool {
        trim(&self.tenants);
        trim(&self.issuers);
        self.tenants.check_key(&tenant.to_string()).is_ok()
            && self.issuers.check_key(&iss.to_string()).is_ok()
    }
}

/// The calls an issued machine token may make: 30 a minute per token.
pub struct MachineCallLimits {
    tokens: DefaultKeyedRateLimiter<String>,
}

impl Default for MachineCallLimits {
    fn default() -> Self {
        Self::new()
    }
}

impl MachineCallLimits {
    pub fn new() -> Self {
        Self {
            tokens: RateLimiter::keyed(Quota::per_minute(nz(CALLS_PER_MACHINE_TOKEN_PER_MINUTE))),
        }
    }

    /// Take one call from the token `jti`'s bucket. `false` when it is
    /// empty.
    pub fn admit(&self, jti: &str) -> bool {
        trim(&self.tokens);
        self.tokens.check_key(&jti.to_string()).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tenant_has_a_burst_of_ten_exchanges() {
        let limits = ExchangeRateLimits::new();
        for i in 0..10 {
            assert!(limits.admit_exchange("t-a", "https://iss"), "exchange {i}");
        }
        assert!(!limits.admit_exchange("t-a", "https://iss"), "the 11th");
        assert!(
            limits.admit_exchange("t-b", "https://iss"),
            "another tenant"
        );
    }

    #[test]
    fn an_issuer_has_600_exchanges_a_minute_across_tenants() {
        let limits = ExchangeRateLimits::new();
        for i in 0..600 {
            assert!(
                limits.admit_exchange(&format!("t-{i}"), "https://shared"),
                "exchange {i}"
            );
        }
        assert!(!limits.admit_exchange("t-new", "https://shared"));
    }

    #[test]
    fn an_address_has_twenty_refusals_a_minute_then_is_held() {
        let limits = ExchangeRateLimits::new();
        let client: IpAddr = "203.0.113.9".parse().unwrap();
        for i in 0..20 {
            assert!(!limits.client_held(client), "before refusal {i}");
            assert!(limits.record_refusal(client), "refusal {i}");
        }
        assert!(!limits.record_refusal(client), "the 21st refusal");
        assert!(limits.client_held(client));
        assert!(!limits.client_held("203.0.113.10".parse().unwrap()));
    }

    #[test]
    fn the_addresses_of_one_ipv6_network_share_their_refusals() {
        let limits = ExchangeRateLimits::new();
        let address = |last: u16| IpAddr::from([0x2001, 0xdb8, 1, 2, 0, 0, 0, last]);
        for i in 0..20 {
            assert!(limits.record_refusal(address(i)), "refusal {i}");
        }
        assert!(!limits.record_refusal(address(20)), "the 21st refusal");
        assert!(limits.client_held(address(21)));
        assert!(!limits.client_held("2001:db8:1:3::1".parse().unwrap()));
    }

    #[test]
    fn a_machine_token_has_thirty_calls_a_minute() {
        let limits = MachineCallLimits::new();
        for i in 0..30 {
            assert!(limits.admit("jti-a"), "call {i}");
        }
        assert!(!limits.admit("jti-a"), "the 31st call");
        assert!(limits.admit("jti-b"), "another token");
    }
}
