// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A run's profiles intersect (AEGIS ADR-140 Updates, 2026-12-13, D-b
//! revised item 4 (d))
//!
//! A run carries a [`ProfileChain`]: its primary profile, the most specific
//! choice made, and the other profiles bounding it. Each of these is
//! gathered at the start:
//!
//! - the starter's: the call's `profile` or `_meta.profile`, the key's or
//!   connection's, the calling run's, or the schedule's, written into the
//!   input by the starting path;
//! - the definition's `profile`, if it names one, read as the starter's own
//!   (a definition naming a profile the starter does not own refuses the
//!   start, deliberately: it fails closed);
//! - for a child, its parent's.
//!
//! A tool is admitted only when every profile of the chain admits it, and
//! the run's bindings are those every profile of the chain holds. A run or
//! schedule may also carry `contexts` naming a subset of its profiles'
//! bindings (D10, relaxed): those narrow it. A call naming a binding outside
//! them is refused at its entry point; one the run inherited, or its
//! schedule stored, that has since left a profile is left out at the start
//! and recorded on the run's start event.

use serde_json::Value;

use crate::application::profile_service::{ProfileError, RunProfiles};
use crate::domain::execution::{
    contexts_chosen, contexts_outside_profile, DroppedConnection, ExecutionContexts, ProfileChain,
    ServerChoice, CONNECTION_GONE, CONNECTION_NOT_IN_EVERY_PROFILE, CONTEXTS_INPUT_KEY,
};
use crate::domain::tenant::TenantId;

/// The refusal when no profile store is wired to read a run's profiles.
fn unavailable() -> ChainRefusal {
    ChainRefusal::Refused(crate::domain::profile::UNAVAILABLE_REFUSAL.to_string())
}

/// One profile's active bindings, read as `person`'s.
async fn bindings_of(
    profiles: &dyn RunProfiles,
    tenant: &TenantId,
    person: Option<&str>,
    profile: uuid::Uuid,
) -> Result<ExecutionContexts, ChainRefusal> {
    let map = profiles.contexts_of(tenant, person, profile).await?;
    Ok(ExecutionContexts::from_value(Some(&Value::Object(map))))
}

/// The refusal of a profile on a platform-wide agent or workflow: it is
/// no person's, so no person's profile can bound it.
pub const DEFINITION_PROFILE_ON_PLATFORM: &str =
    "A platform-wide agent or workflow cannot carry a profile.";

/// The refusal of a definition naming a profile its saver does not own.
pub const DEFINITION_PROFILE_NOT_YOURS: &str =
    "The profile this definition names is not one of your profiles.";

/// Why a run's profiles could not be resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChainRefusal {
    /// Refused with a sentence the caller reads: the profile is gone or
    /// not the person's, a shape is wrong, or profiles are unavailable.
    Refused(String),
    /// Reading a profile failed.
    Failed(String),
}

impl From<ProfileError> for ChainRefusal {
    fn from(e: ProfileError) -> Self {
        match e {
            ProfileError::NotFound => {
                Self::Refused(crate::domain::execution::PROFILE_GONE.to_string())
            }
            ProfileError::Refused(sentence) => Self::Refused(sentence),
            other => Self::Failed(other.to_string()),
        }
    }
}

impl std::fmt::Display for ChainRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(sentence) => f.write_str(sentence),
            Self::Failed(reason) => write!(f, "reading the run's profiles failed: {reason}"),
        }
    }
}

/// The bindings every profile of `chain` holds, each profile read as
/// `person`'s; an empty chain holds none.
pub async fn chain_contexts(
    profiles: &dyn RunProfiles,
    tenant: &TenantId,
    person: Option<&str>,
    chain: &ProfileChain,
) -> Result<ExecutionContexts, ChainRefusal> {
    let mut each = chain.all().into_iter();
    let Some(first) = each.next() else {
        return Ok(ExecutionContexts::default());
    };
    let mut held = bindings_of(profiles, tenant, person, first).await?;
    for bound in each {
        held = held.narrowed_by(&bindings_of(profiles, tenant, person, bound).await?);
    }
    Ok(held)
}

/// The refusal of a start on the profile `profile`, which names the
/// connections `labels` of another workspace (Zaru ADR-0085 S7).
pub fn connections_of_another_workspace(profile: &str, labels: &[String]) -> String {
    let named = labels
        .iter()
        .map(|label| format!("'{label}'"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "The profile '{profile}' names connections that are in another workspace: {named}. A \
         connection works only in the workspace it was added in. Add it in this workspace, \
         choose the new one in the profile, then start the run again."
    )
}

/// The start of a run on `input` (an object): its chain, read from the
/// input's reserved keys, bounded by the definition's profile; every
/// profile of it read as `person`'s (one not theirs refuses the start with
/// the profile-gone sentence, and one naming a connection of another
/// workspace with [`connections_of_another_workspace`]). The input's
/// `contexts` become the chain's
/// bindings with any the input names applied over them, narrowed to the
/// chain's; the chain is written back. Answers the bindings left out, each
/// that a profile names and that no longer exists among them. An
/// input carrying no profile and a definition naming none is left as it is.
pub async fn resolve_start(
    profiles: Option<&dyn RunProfiles>,
    tenant: &TenantId,
    person: Option<&str>,
    definition: Option<uuid::Uuid>,
    input: &mut Value,
) -> Result<Vec<DroppedConnection>, ChainRefusal> {
    let chain = ProfileChain::from_input(input)
        .map_err(|sentence| ChainRefusal::Refused(sentence.to_string()))?
        .narrowed_by(definition);
    if chain.is_empty() {
        return Ok(Vec::new());
    }
    let profiles = profiles.ok_or_else(unavailable)?;
    let held = chain_contexts(profiles, tenant, person, &chain).await?;
    let mut gone: Vec<String> = Vec::new();
    for profile in chain.all() {
        for id in profiles.gone_of(tenant, person, profile).await? {
            if !gone.contains(&id) {
                gone.push(id);
            }
        }
        let labels = profiles.elsewhere_of(tenant, person, profile).await?;
        if !labels.is_empty() {
            let name = profiles
                .name_of(tenant, person, profile)
                .await
                .unwrap_or_else(|| profile.to_string());
            return Err(ChainRefusal::Refused(connections_of_another_workspace(
                &name, &labels,
            )));
        }
    }
    let own = input.get(CONTEXTS_INPUT_KEY);
    let (contexts, mut dropped) = if contexts_chosen(own) {
        let own = ExecutionContexts::from_value(own);
        let dropped: Vec<DroppedConnection> = own
            .outside(&held)
            .into_iter()
            .map(|(server, binding_id)| {
                let reason = if gone.contains(&binding_id) {
                    CONNECTION_GONE
                } else {
                    CONNECTION_NOT_IN_EVERY_PROFILE
                };
                DroppedConnection {
                    server,
                    binding_id,
                    reason: reason.to_string(),
                }
            })
            .collect();
        // The servers the input names take its choice, narrowed to what
        // the chain holds; one left with no binding at all is left out,
        // never given the chain's others in its place.
        let kept = own.narrowed_by(&held);
        let mut contexts = held.overlaid_by(&kept);
        for (server, choice) in own.servers() {
            if matches!(choice, ServerChoice::Bindings(_))
                && kept.server(server) == ServerChoice::NotGiven
            {
                contexts = contexts.without(server);
            }
        }
        (contexts, dropped)
    } else {
        (held, Vec::new())
    };
    for binding_id in gone {
        if !dropped.iter().any(|d| d.binding_id == binding_id) {
            dropped.push(DroppedConnection {
                server: String::new(),
                binding_id,
                reason: CONNECTION_GONE.to_string(),
            });
        }
    }
    if let Value::Object(map) = input {
        map.insert(CONTEXTS_INPUT_KEY.to_string(), contexts.to_value());
    }
    chain.write_into(input);
    Ok(dropped)
}

/// The refusal of a call that names its own `contexts` beside `chain`
/// (AEGIS ADR-140 D10, relaxed): `Some` with the sentence naming the first
/// profile of the chain that does not hold a binding it names; `None` when
/// every profile holds every one, or it names none, or the chain is empty.
pub async fn contexts_outside_chain(
    profiles: Option<&dyn RunProfiles>,
    tenant: &TenantId,
    person: Option<&str>,
    chain: &ProfileChain,
    contexts: Option<&Value>,
) -> Result<Option<String>, ChainRefusal> {
    if chain.primary().is_none() || !contexts_chosen(contexts) {
        return Ok(None);
    }
    let profiles = profiles.ok_or_else(unavailable)?;
    let chosen = ExecutionContexts::from_value(contexts);
    // The refusal names the profile of the chain that does not hold the
    // binding, the first such in the chain's order (the coordinator's
    // ruling on #599): the definition's, when it is the one.
    for profile in chain.all() {
        let held = bindings_of(profiles, tenant, person, profile).await?;
        if chosen.outside(&held).is_empty() {
            continue;
        }
        let name = profiles
            .name_of(tenant, person, profile)
            .await
            .unwrap_or_else(|| profile.to_string());
        return Ok(Some(contexts_outside_profile(&name)));
    }
    Ok(None)
}

/// Whether a definition may be saved naming `profile`: never on a
/// platform-wide definition, and only a profile its saver `person` owns.
pub async fn check_definition_profile(
    profiles: Option<&dyn RunProfiles>,
    tenant: &TenantId,
    person: Option<&str>,
    profile: Option<uuid::Uuid>,
    platform_wide: bool,
) -> Result<(), String> {
    let Some(profile) = profile else {
        return Ok(());
    };
    if platform_wide {
        return Err(DEFINITION_PROFILE_ON_PLATFORM.to_string());
    }
    let profiles =
        profiles.ok_or_else(|| crate::domain::profile::UNAVAILABLE_REFUSAL.to_string())?;
    match profiles.contexts_of(tenant, person, profile).await {
        Ok(_) => Ok(()),
        Err(ProfileError::NotFound) => Err(DEFINITION_PROFILE_NOT_YOURS.to_string()),
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(test)]
#[path = "profile_chain_tests.rs"]
mod tests;
