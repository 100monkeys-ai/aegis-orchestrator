// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A run's profiles intersect at its start (AEGIS ADR-140 Updates,
//! 2026-12-13, D-b revised item 4 (d)), over a fake store of one person's
//! profiles.

use super::*;
use crate::application::profile_service::ProfileAdmission;
use crate::domain::execution::{
    CONNECTION_NOT_IN_EVERY_PROFILE, CONTEXTS_INPUT_KEY, PROFILE_BOUNDS_INPUT_KEY, PROFILE_GONE,
    PROFILE_INPUT_KEY,
};
use crate::domain::profile::{ToolAllowList, ToolPattern};
use async_trait::async_trait;
use serde_json::json;
use std::collections::HashMap;

const PERSON: &str = "owner-1";
const MAIL_A: &str = "4f6b1c1e-2d3a-4b5c-8d7e-9f0a1b2c3d4e";
const MAIL_B: &str = "9a8b7c6d-5e4f-4a3b-8c2d-1e0f9a8b7c6d";
const CAL: &str = "1a2b3c4d-5e6f-4a7b-8c9d-0e1f2a3b4c5d";

/// `PERSON`'s profiles: each its bindings as a `contexts` map.
struct Profiles(HashMap<uuid::Uuid, (&'static str, Value)>);

#[async_trait]
impl RunProfiles for Profiles {
    async fn name_of(&self, _: &TenantId, person: Option<&str>, id: uuid::Uuid) -> Option<String> {
        (person == Some(PERSON))
            .then(|| self.0.get(&id).map(|(name, _)| name.to_string()))
            .flatten()
    }
    async fn contexts_of(
        &self,
        _: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<serde_json::Map<String, Value>, ProfileError> {
        match (person, self.0.get(&id)) {
            (Some(PERSON), Some((_, contexts))) => Ok(contexts.as_object().unwrap().clone()),
            _ => Err(ProfileError::NotFound),
        }
    }
    async fn admission_of(
        &self,
        _: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<ProfileAdmission, ProfileError> {
        self.contexts_of(&TenantId::consumer(), person, id).await?;
        Ok(ProfileAdmission {
            tools: ToolAllowList(vec![ToolPattern::parse("mail.*").unwrap()]),
            families: vec![],
        })
    }
}

/// "Wide" holds both mailboxes and the calendar; "Narrow" one mailbox.
fn wide_and_narrow() -> (Profiles, uuid::Uuid, uuid::Uuid) {
    let (wide, narrow) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let profiles = Profiles(HashMap::from([
        (
            wide,
            ("Wide", json!({ "imap": [MAIL_A, MAIL_B], "caldav": [CAL] })),
        ),
        (narrow, ("Narrow", json!({ "imap": [MAIL_A] }))),
    ]));
    (profiles, wide, narrow)
}

fn tenant() -> TenantId {
    TenantId::consumer()
}

async fn started(
    profiles: &Profiles,
    person: &str,
    definition: Option<uuid::Uuid>,
    mut input: Value,
) -> (Result<Vec<DroppedConnection>, ChainRefusal>, Value) {
    let answer = resolve_start(
        Some(profiles),
        &tenant(),
        Some(person),
        definition,
        &mut input,
    )
    .await;
    (answer, input)
}

/// A definition's profile narrows a starter on a wider one: the run carries
/// the starter's profile bounded by the definition's, and only the bindings
/// both hold.
#[tokio::test]
async fn a_definition_profile_narrows_a_starter_with_a_wider_profile() {
    let (profiles, wide, narrow) = wide_and_narrow();
    let (answer, input) = started(
        &profiles,
        PERSON,
        Some(narrow),
        json!({ "topic": "x", PROFILE_INPUT_KEY: wide.to_string() }),
    )
    .await;
    assert_eq!(answer, Ok(Vec::new()), "the start was {answer:?}");
    assert_eq!(
        input,
        json!({
            "topic": "x",
            PROFILE_INPUT_KEY: wide.to_string(),
            PROFILE_BOUNDS_INPUT_KEY: [narrow.to_string()],
            CONTEXTS_INPUT_KEY: { "imap": [MAIL_A] },
        }),
        "a run of a definition on Narrow, started on Wide, did not carry Wide bounded by Narrow"
    );
}

/// A starter on a narrower profile narrows a definition on a wider one; a
/// definition's profile alone becomes the run's.
#[tokio::test]
async fn a_starter_with_a_narrower_profile_narrows_a_wider_definition() {
    let (profiles, wide, narrow) = wide_and_narrow();
    let (answer, input) = started(
        &profiles,
        PERSON,
        Some(wide),
        json!({ PROFILE_INPUT_KEY: narrow.to_string() }),
    )
    .await;
    assert_eq!(answer, Ok(Vec::new()), "the start was {answer:?}");
    assert_eq!(
        input,
        json!({
            PROFILE_INPUT_KEY: narrow.to_string(),
            PROFILE_BOUNDS_INPUT_KEY: [wide.to_string()],
            CONTEXTS_INPUT_KEY: { "imap": [MAIL_A] },
        })
    );
    let (answer, alone) = started(&profiles, PERSON, Some(wide), json!({})).await;
    assert_eq!(answer, Ok(Vec::new()), "the start was {answer:?}");
    assert_eq!(
        alone,
        json!({
            PROFILE_INPUT_KEY: wide.to_string(),
            CONTEXTS_INPUT_KEY: { "imap": [MAIL_A, MAIL_B], "caldav": [CAL] },
        }),
        "a definition's profile alone was not the run's"
    );
}

/// A definition's profile is read as the starter's own: a start by someone
/// who does not own it is refused with the profile-gone sentence, and so is
/// a bound that is not the starter's.
#[tokio::test]
async fn a_definition_profile_the_starter_does_not_own_refuses_the_start() {
    let (profiles, wide, _) = wide_and_narrow();
    let (answer, _) = started(&profiles, "someone-else", Some(wide), json!({})).await;
    assert_eq!(answer, Err(ChainRefusal::Refused(PROFILE_GONE.to_string())));
    let (answer, _) = started(
        &profiles,
        PERSON,
        Some(uuid::Uuid::new_v4()),
        json!({ PROFILE_INPUT_KEY: wide.to_string() }),
    )
    .await;
    assert_eq!(answer, Err(ChainRefusal::Refused(PROFILE_GONE.to_string())));
}

/// A child narrows its parent: it inherits the parent's chain and the
/// bindings written at its start, bounded by its own definition's profile;
/// the inherited binding the definition's profile does not hold is left
/// out, and recorded with its reason.
#[tokio::test]
async fn a_child_narrows_its_parent_and_records_what_it_left_out() {
    let (profiles, wide, narrow) = wide_and_narrow();
    let inherited = json!({
        PROFILE_INPUT_KEY: wide.to_string(),
        CONTEXTS_INPUT_KEY: { "imap": [MAIL_A, MAIL_B], "caldav": [CAL] },
    });
    let (answer, input) = started(&profiles, PERSON, Some(narrow), inherited).await;
    let dropped = answer.expect("the child starts");
    assert_eq!(
        input,
        json!({
            PROFILE_INPUT_KEY: wide.to_string(),
            PROFILE_BOUNDS_INPUT_KEY: [narrow.to_string()],
            CONTEXTS_INPUT_KEY: { "imap": [MAIL_A] },
        })
    );
    let left_out: Vec<(String, String)> = dropped
        .iter()
        .map(|d| (d.server.clone(), d.binding_id.clone()))
        .collect();
    assert_eq!(
        left_out,
        vec![
            ("caldav".to_string(), CAL.to_string()),
            ("imap".to_string(), MAIL_B.to_string())
        ],
        "the bindings left out were not recorded: {dropped:?}"
    );
    assert!(
        dropped
            .iter()
            .all(|d| d.reason == CONNECTION_NOT_IN_EVERY_PROFILE),
        "{dropped:?}"
    );
}

/// A run may carry its profile with a subset of its bindings: the subset
/// replaces the profile's choice for the servers it names and the others
/// keep the profile's.
#[tokio::test]
async fn a_profile_with_a_subset_of_its_bindings_is_kept_and_narrows() {
    let (profiles, wide, _) = wide_and_narrow();
    let (answer, input) = started(
        &profiles,
        PERSON,
        None,
        json!({ PROFILE_INPUT_KEY: wide.to_string(), CONTEXTS_INPUT_KEY: { "imap": MAIL_B } }),
    )
    .await;
    assert_eq!(answer, Ok(Vec::new()), "the start was {answer:?}");
    assert_eq!(
        input,
        json!({
            PROFILE_INPUT_KEY: wide.to_string(),
            CONTEXTS_INPUT_KEY: { "imap": [MAIL_B], "caldav": [CAL] },
        })
    );
}

/// Raw bindings with no profile, and no definition profile, are left alone
/// (D5).
#[tokio::test]
async fn raw_bindings_without_a_profile_are_left_alone() {
    let (profiles, _, _) = wide_and_narrow();
    let raw = json!({ CONTEXTS_INPUT_KEY: { "imap": MAIL_B } });
    let (answer, input) = started(&profiles, PERSON, None, raw.clone()).await;
    assert_eq!((answer, input), (Ok(Vec::new()), raw));
}

/// A call naming its own connections beside its chain is refused, with the
/// profile that does not hold the binding named (the coordinator's ruling
/// on #599: the definition's, when it is the one), when one binding is not
/// every profile's; a subset passes.
#[tokio::test]
async fn a_binding_outside_the_chain_is_refused_and_a_subset_passes() {
    let (profiles, wide, narrow) = wide_and_narrow();
    let chain = ProfileChain::of(Some(wide), [narrow]);
    let outside = contexts_outside_chain(
        Some(&profiles),
        &tenant(),
        Some(PERSON),
        &chain,
        Some(&json!({ "imap": MAIL_B })),
    )
    .await;
    assert_eq!(
        outside,
        Ok(Some(crate::domain::execution::contexts_outside_profile(
            "Narrow"
        )))
    );
    for contexts in [
        json!({ "imap": MAIL_A }),
        json!({}),
        json!({ "imap": null }),
    ] {
        let within = contexts_outside_chain(
            Some(&profiles),
            &tenant(),
            Some(PERSON),
            &chain,
            Some(&contexts),
        )
        .await;
        assert_eq!(within, Ok(None), "{contexts} was refused");
    }
}

/// The bindings of a chain are those every profile of it holds.
#[tokio::test]
async fn a_chains_bindings_are_those_every_profile_holds() {
    let (profiles, wide, narrow) = wide_and_narrow();
    let both = chain_contexts(
        &profiles,
        &tenant(),
        Some(PERSON),
        &ProfileChain::of(Some(wide), [narrow]),
    )
    .await
    .expect("read");
    assert_eq!(both.to_value(), json!({ "imap": [MAIL_A] }));
}

/// A definition may name only a profile its saver owns, and a
/// platform-wide one none.
#[tokio::test]
async fn a_definition_names_only_its_savers_own_profile() {
    let (profiles, wide, _) = wide_and_narrow();
    let check = |person: &'static str, profile: Option<uuid::Uuid>, platform_wide: bool| {
        let profiles = &profiles;
        async move {
            check_definition_profile(
                Some(profiles),
                &tenant(),
                Some(person),
                profile,
                platform_wide,
            )
            .await
        }
    };
    assert_eq!(check(PERSON, Some(wide), false).await, Ok(()));
    assert_eq!(check(PERSON, None, true).await, Ok(()));
    assert_eq!(
        check("someone-else", Some(wide), false).await,
        Err(DEFINITION_PROFILE_NOT_YOURS.to_string())
    );
    assert_eq!(
        check(PERSON, Some(wide), true).await,
        Err(DEFINITION_PROFILE_ON_PLATFORM.to_string())
    );
}
