// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Why a tool refused a call, beside the sentence it answers.
//!
//! A tool answers its refusal as `{"tool", "error"}`, a sentence for an agent.
//! A REST action route answers the same refusal with an HTTP status, so it
//! needs the cause too. The tool notes the cause where it makes the sentence
//! ([`refused`]), and the route reads it with the answer ([`noting`]). A cause
//! counts only for the very sentence it was noted with; a refusal with none is
//! a failure of the server's, never the caller's.

use std::fmt::Display;
use std::future::Future;
use std::sync::Mutex;

use crate::application::edge::manage_groups::ManageGroupError;
use crate::application::edge::manage_rings::RingError;
use crate::application::edge::manage_spokes::SpokeError;
use crate::application::edge::manage_tags::ManageTagsError;
use crate::application::edge::revoke_edge::RevokeEdgeError;
use crate::application::host_state_service::HostStateError;
use crate::application::provider_state_service::ProviderStateError;

/// The cause of a refusal, one for each status a REST route answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusalCause {
    /// What was asked for is not valid.
    Invalid,
    /// The caller may not do it.
    Forbidden,
    /// It names something that does not exist for the caller.
    NotFound,
    /// It does not fit what is stored now.
    Conflict,
    /// This node cannot tell or do it just now.
    Unavailable,
    /// The server failed.
    Internal,
}

/// A refusal as it was noted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub cause: RefusalCause,
    pub sentence: String,
}

tokio::task_local! {
    /// The last refusal the running call noted.
    static NOTED: Mutex<Option<Refusal>>;
}

/// Runs `call`, and answers with it the last refusal noted in it.
pub async fn noting<T>(call: impl Future<Output = T>) -> (T, Option<Refusal>) {
    let whole = async move {
        let answer = call.await;
        let noted = NOTED.with(|noted| noted.lock().unwrap().take());
        (answer, noted)
    };
    NOTED.scope(Mutex::default(), whole).await
}

/// Notes that `sentence` refuses for `cause`, and answers the sentence. Where
/// nobody asked for the cause ([`noting`]) nothing is kept.
pub fn refused(cause: RefusalCause, sentence: String) -> String {
    let refusal = Refusal {
        cause,
        sentence: sentence.clone(),
    };
    let _ = NOTED.try_with(|noted| *noted.lock().unwrap() = Some(refusal));
    sentence
}

/// [`refused`], for a sentence that is always the same.
pub fn refused_with(cause: RefusalCause, sentence: &'static str) -> &'static str {
    refused(cause, sentence.to_string());
    sentence
}

/// [`refused`], because what was asked for is not valid.
pub fn invalid(sentence: String) -> String {
    refused(RefusalCause::Invalid, sentence)
}

/// The sentence of a service's error, noted with its cause.
pub fn refused_by<E>(e: E) -> String
where
    E: Display,
    RefusalCause: for<'a> From<&'a E>,
{
    refused(RefusalCause::from(&e), e.to_string())
}

impl From<&HostStateError> for RefusalCause {
    fn from(e: &HostStateError) -> Self {
        use HostStateError as E;
        match e {
            E::Invalid(_) | E::NoTargets(_) | E::Unavailable(_) => Self::Invalid,
            E::NotFound(_) => Self::NotFound,
            E::Repository(_) => Self::Internal,
            // ADR-157 D6: this node runs on a host the apply targets; another
            // member can run it.
            E::OwnHost(_) => Self::Conflict,
            // ADR-157 Updates, 2026-12-11: the spoke already runs an enrolled
            // daemon.
            E::Enrolled(_) => Self::Conflict,
            // ADR-157 Update host-state-from-the-cut-2026-12-22, H4: another
            // version became active between the step's registration and its
            // apply.
            E::Moved(_) => Self::Conflict,
            // No host of the target was on the approval card.
            E::NotApproved(_) => Self::Conflict,
        }
    }
}

impl From<&ProviderStateError> for RefusalCause {
    fn from(e: &ProviderStateError) -> Self {
        use ProviderStateError as E;
        match e {
            E::Invalid(_) => Self::Invalid,
            E::NotFound(_) => Self::NotFound,
            E::Conflict(_) => Self::Conflict,
            E::Forbidden(_) => Self::Forbidden,
            E::Unavailable(_) => Self::Unavailable,
            E::Repository(_) => Self::Internal,
        }
    }
}

impl From<&SpokeError> for RefusalCause {
    fn from(e: &SpokeError) -> Self {
        match e {
            SpokeError::Invalid(_) => Self::Invalid,
            SpokeError::NotFound(_) => Self::NotFound,
            SpokeError::Exists(_) => Self::Conflict,
            SpokeError::Repository(_) => Self::Internal,
        }
    }
}

impl From<&RingError> for RefusalCause {
    fn from(e: &RingError) -> Self {
        match e {
            RingError::Invalid(_) => Self::Invalid,
            RingError::NotFound(_) => Self::NotFound,
            RingError::Exists(_) => Self::Conflict,
            RingError::Repository(_) => Self::Internal,
        }
    }
}

impl From<&ManageGroupError> for RefusalCause {
    fn from(e: &ManageGroupError) -> Self {
        match e {
            ManageGroupError::Exists => Self::Conflict,
            ManageGroupError::NotFound | ManageGroupError::CrossTenant => Self::NotFound,
            ManageGroupError::Name => Self::Invalid,
            ManageGroupError::Other(_) => Self::Internal,
        }
    }
}

impl From<&ManageTagsError> for RefusalCause {
    fn from(e: &ManageTagsError) -> Self {
        match e {
            ManageTagsError::NotFound => Self::NotFound,
            ManageTagsError::EmptyName => Self::Invalid,
            // The host's labels are fixed by its enrolment.
            ManageTagsError::RunsBuilds => Self::Conflict,
            ManageTagsError::Repo(_) => Self::Internal,
        }
    }
}

impl From<&RevokeEdgeError> for RefusalCause {
    fn from(e: &RevokeEdgeError) -> Self {
        match e {
            RevokeEdgeError::NotFound => Self::NotFound,
            RevokeEdgeError::Repo(_) => Self::Internal,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_call_answers_with_the_last_refusal_it_noted() {
        let (answer, noted) = noting(async {
            let _ = invalid("first".to_string());
            refused_by(SpokeError::Exists("db".to_string()))
        })
        .await;
        let noted = noted.expect("a refusal is noted");
        assert_eq!(noted.cause, RefusalCause::Conflict);
        assert_eq!(noted.sentence, answer);
    }

    #[tokio::test]
    async fn a_call_that_refuses_nothing_notes_nothing() {
        let _ = invalid("outside any call".to_string());
        assert_eq!(noting(async { 1 }).await, (1, None));
    }

    /// What a store could not do is never the caller's fault.
    #[test]
    fn a_failed_store_is_the_servers_failure() {
        let gone = || "gone".to_string();
        for cause in [
            RefusalCause::from(&SpokeError::Repository(gone())),
            RefusalCause::from(&RingError::Repository(gone())),
            RefusalCause::from(&ManageTagsError::Repo(gone())),
            RefusalCause::from(&RevokeEdgeError::Repo(gone())),
            RefusalCause::from(&ManageGroupError::Other(anyhow::anyhow!("gone"))),
        ] {
            assert_eq!(cause, RefusalCause::Internal);
        }
    }
}
