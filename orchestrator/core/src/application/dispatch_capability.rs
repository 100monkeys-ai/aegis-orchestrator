// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The capability an agent container presents on the dispatch gateway.
//!
//! `/v1/dispatch-gateway` is the container's channel to this orchestrator
//! (`assets/bootstrap.py`). It is exempt from the bearer check, and a call
//! once named only its execution's id, which is not a secret: anyone who
//! reached the route could have a model call made, attributed to that
//! execution or, for an id nobody launched, to no one.
//!
//! Now each execution's launch mints a random token, given to its container
//! as `AEGIS_DISPATCH_TOKEN` and kept here only as its SHA-256. A dispatch
//! call must carry it (`X-Aegis-Dispatch-Token`) for the execution it names;
//! a call without it, with another execution's, or for an execution this
//! process did not launch is refused. The token is revoked when the
//! execution's supervising task ends, however it ends, by dropping the
//! [`DispatchGrant`] that task holds.
//!
//! The registry is this process's: an execution is run by the process that
//! launched it, and one an earlier process left unfinished is failed at
//! start (`fail_executions_cut_by_restart`), so a token never outlives the
//! process that could verify it.
//!
//! A live token also names the customer its execution runs for, by which
//! the places for large request bodies are counted.
//!
//! Beside the token the registry keeps whether the run was started as a judge
//! of another ([`as_judge`]), which its starter says and nothing in the run
//! can change. The inner loop reads it to hold a judge's commands to their
//! time.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use base64::Engine;
use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::domain::execution::ExecutionId;
use crate::domain::shared_kernel::TenantId;

/// The request header carrying the token.
pub const DISPATCH_TOKEN_HEADER: &str = "x-aegis-dispatch-token";
/// The container environment variable carrying the token.
pub const DISPATCH_TOKEN_ENV: &str = "AEGIS_DISPATCH_TOKEN";

tokio::task_local! {
    /// Set while a judge is being started ([`as_judge`]).
    static STARTING_A_JUDGE: ();
}

/// Run `start`, which starts one execution, as the start of a judge: the
/// grant minted in it says so for as long as the run lives.
pub async fn as_judge<F: std::future::Future>(start: F) -> F::Output {
    STARTING_A_JUDGE.scope((), start).await
}

/// Whether the caller runs inside [`as_judge`]. A task spawned there does not:
/// a start that goes on in one carries the answer along.
pub fn starting_a_judge() -> bool {
    STARTING_A_JUDGE.try_with(|_| ()).is_ok()
}

/// What is kept of an execution's token.
struct Held {
    /// Its SHA-256.
    digest: [u8; 32],
    /// Whom the execution runs for.
    customer: TenantId,
    /// Whether the execution was started as a judge.
    judge: bool,
}

/// The tokens of the executions this process runs, by their SHA-256.
#[derive(Default)]
pub struct DispatchCapabilities {
    held: Mutex<HashMap<ExecutionId, Held>>,
}

/// An execution's grant: the token for its container, revoked on drop.
pub struct DispatchGrant {
    execution_id: ExecutionId,
    token: String,
    registry: &'static DispatchCapabilities,
}

impl DispatchGrant {
    /// The token to give the execution's container, once.
    pub fn token(&self) -> &str {
        &self.token
    }
}

impl std::fmt::Debug for DispatchGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DispatchGrant")
            .field("execution_id", &self.execution_id)
            .finish_non_exhaustive()
    }
}

impl Drop for DispatchGrant {
    fn drop(&mut self) {
        self.registry.revoke(&self.execution_id);
    }
}

fn digest(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

impl DispatchCapabilities {
    /// This process's registry.
    pub fn global() -> &'static DispatchCapabilities {
        static REGISTRY: OnceLock<DispatchCapabilities> = OnceLock::new();
        REGISTRY.get_or_init(DispatchCapabilities::default)
    }

    /// Mint the token of `execution_id`, which runs for `customer`, replacing
    /// any it had, as the start it is called in was made
    /// ([`starting_a_judge`]).
    pub fn mint(&'static self, execution_id: ExecutionId, customer: TenantId) -> DispatchGrant {
        self.mint_for(execution_id, customer, starting_a_judge())
    }

    /// [`Self::mint`] for a start that already read whether it is a judge's.
    pub fn mint_for(
        &'static self,
        execution_id: ExecutionId,
        customer: TenantId,
        judge: bool,
    ) -> DispatchGrant {
        let mut bytes = [0u8; 32];
        OsRng.fill_bytes(&mut bytes);
        let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
        let digest = digest(&token);
        self.held.lock().expect("dispatch registry").insert(
            execution_id,
            Held {
                digest,
                customer,
                judge,
            },
        );
        DispatchGrant {
            execution_id,
            token,
            registry: self,
        }
    }

    /// Whether `token` is `execution_id`'s live token, compared in
    /// constant time.
    pub fn verify(&self, execution_id: &ExecutionId, token: &str) -> bool {
        let held = self
            .held
            .lock()
            .expect("dispatch registry")
            .get(execution_id)
            .map(|held| held.digest);
        match held {
            Some(held) => bool::from(held.ct_eq(&digest(token))),
            None => false,
        }
    }

    /// The customer whose execution holds the live token `token`, if one
    /// does.
    pub fn customer_of(&self, token: &str) -> Option<TenantId> {
        let digest = digest(token);
        let held = self.held.lock().expect("dispatch registry");
        let holder = held
            .values()
            .find(|held| bool::from(held.digest.ct_eq(&digest)));
        holder.map(|held| held.customer.clone())
    }

    /// Whether `execution_id` was started as a judge; `None` when it holds no
    /// grant here, and then nothing is known of how it was started.
    pub fn started_as_judge(&self, execution_id: &ExecutionId) -> Option<bool> {
        self.held
            .lock()
            .expect("dispatch registry")
            .get(execution_id)
            .map(|held| held.judge)
    }

    /// Revoke `execution_id`'s token.
    pub fn revoke(&self, execution_id: &ExecutionId) {
        self.held
            .lock()
            .expect("dispatch registry")
            .remove(execution_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> &'static DispatchCapabilities {
        Box::leak(Box::default())
    }

    #[test]
    fn an_executions_own_token_is_accepted_and_nothing_else_is() {
        let r = registry();
        let a = ExecutionId::new();
        let b = ExecutionId::new();
        let grant_a = r.mint(a, TenantId::consumer());
        let grant_b = r.mint(b, TenantId::consumer());
        assert!(r.verify(&a, grant_a.token()));
        assert!(!r.verify(&a, grant_b.token()), "another execution's token");
        assert!(!r.verify(&a, ""), "no token");
        assert!(!r.verify(&a, "guess"), "a guess");
        assert!(
            !r.verify(&ExecutionId::new(), grant_a.token()),
            "an execution never launched"
        );
        assert_ne!(grant_a.token(), grant_b.token());
        assert!(grant_a.token().len() >= 43, "at least 256 bits");
    }

    #[test]
    fn the_token_is_revoked_when_the_grant_is_dropped() {
        let r = registry();
        let a = ExecutionId::new();
        let grant = r.mint(a, TenantId::consumer());
        let token = grant.token().to_string();
        assert!(r.verify(&a, &token));
        drop(grant);
        assert!(!r.verify(&a, &token));
        assert_eq!(r.customer_of(&token), None);
    }

    #[test]
    fn a_live_token_names_its_executions_customer() {
        let r = registry();
        let customer = |name: &str| TenantId::new(name).unwrap();
        let one = r.mint(ExecutionId::new(), customer("one"));
        let two = r.mint(ExecutionId::new(), customer("two"));
        assert_eq!(r.customer_of(one.token()), Some(customer("one")));
        assert_eq!(r.customer_of(two.token()), Some(customer("two")));
        assert_eq!(r.customer_of(""), None);
        assert_eq!(r.customer_of("guess"), None);
    }

    #[test]
    fn only_the_tokens_digest_is_kept() {
        let r = registry();
        let a = ExecutionId::new();
        let grant = r.mint(a, TenantId::consumer());
        let held = r.held.lock().unwrap().get(&a).unwrap().digest;
        assert_eq!(held, digest(grant.token()));
        assert_ne!(&held[..], grant.token().as_bytes());
    }

    #[tokio::test]
    async fn a_grant_minted_in_a_judges_start_is_a_judges() {
        let r = registry();
        let judge = ExecutionId::new();
        let other = ExecutionId::new();
        let grant = as_judge(async { r.mint(judge, TenantId::consumer()) }).await;
        let _other = r.mint(other, TenantId::consumer());
        assert_eq!(r.started_as_judge(&judge), Some(true));
        assert_eq!(r.started_as_judge(&other), Some(false));
        drop(grant);
        assert_eq!(r.started_as_judge(&judge), None, "no grant, no answer");
    }

    #[test]
    fn a_grant_never_prints_its_token() {
        let r = registry();
        let grant = r.mint(ExecutionId::new(), TenantId::consumer());
        assert!(!format!("{grant:?}").contains(grant.token()));
    }
}
