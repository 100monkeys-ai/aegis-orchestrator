// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The App's connection that a plan or an apply of a provider state names by
//! its id (AEGIS ADR-157, Update of 2026-12-30, R12).

use super::host_states::SHOWN_APP;
use super::*;
use crate::application::refusal_cause::invalid;
use crate::domain::app_connection::{fitting, AppConnection};
use crate::domain::provider_api::APP_CONNECTION;
use crate::domain::provider_state::ProviderState;

/// The argument by which a plan or an apply names it.
pub(super) const NAMED_CONNECTION: &str = "connection";

/// The connection `args` name, if any.
pub(super) fn named_in(args: &Value) -> Option<&str> {
    let named = args.get(NAMED_CONNECTION)?.as_str()?.trim();
    (!named.is_empty()).then_some(named)
}

impl ToolInvocationService {
    /// Whether the calls of `state` carry an App's connection.
    pub(super) async fn takes_app(&self, tenant: &TenantId, state: &ProviderState) -> bool {
        let Some(service) = &self.provider_state_service else {
            return false;
        };
        // One that cannot be read is refused where its calls are made out.
        let Ok(provider) = service
            .get_provider(tenant, &state.manifest.spec.provider)
            .await
        else {
            return false;
        };
        provider.spec.connection.as_deref() == Some(APP_CONNECTION)
            && state.manifest.spec.resources.iter().any(|resource| {
                let kind = resource.get("kind").and_then(Value::as_str);
                kind.and_then(|kind| provider.spec.kind(kind))
                    .is_some_and(|kind| kind.api().is_some())
            })
    }

    /// Whether the App's connection that `card`, the arguments of an apply that
    /// waited, names is still an active one of `person` for the App and the
    /// installation the card showed. One that cannot be read is not.
    pub(super) async fn app_of_card_stands(
        &self,
        tenant: &TenantId,
        person: &str,
        card: &Value,
    ) -> bool {
        let Some(named) = named_in(card) else {
            return true;
        };
        let id = uuid::Uuid::parse_str(named).ok();
        let shown = card.get(SHOWN_APP).and_then(Value::as_str);
        let (Some(shown), Some(source)) = (shown, self.tool_credentials.as_ref()) else {
            return false;
        };
        source
            .app_connections(tenant, person)
            .await
            .is_ok_and(|mine| {
                mine.iter()
                    .any(|app| Some(app.id.0) == id && app.settings.are_shown_by(shown))
            })
    }

    /// The App's connection a plan or an apply of `state` acting for `person`
    /// uses: the one `named`, which must be theirs and active. None for a
    /// state whose calls take none, and naming one is then refused, so that no
    /// yes given for it can count for another provider.
    pub(super) async fn named_app(
        &self,
        tenant: &TenantId,
        person: Option<&str>,
        state: &ProviderState,
        named: Option<&str>,
    ) -> Result<Option<AppConnection>, String> {
        let provider = &state.manifest.spec.provider;
        if !self.takes_app(tenant, state).await {
            return match named {
                None => Ok(None),
                Some(_) => Err(invalid(format!(
                    "The provider {provider} takes no App's connection, so leave out `connection`. Nothing was sent."
                ))),
            };
        }
        let Some((person, source)) = person.zip(self.tool_credentials.as_ref()) else {
            return Err(invalid(format!(
                "The provider {provider} needs a person's own App's connection, and this acts for no person. Nothing was sent."
            )));
        };
        let mine = source
            .app_connections(tenant, person)
            .await
            .map_err(|e| format!("your App's connections could not be read: {e}"))?;
        let why = match named {
            None => "this names none",
            Some(named) => {
                let id = uuid::Uuid::parse_str(named).ok();
                if let Some(app) = mine.iter().find(|app| Some(app.id.0) == id) {
                    return Ok(Some(app.clone()));
                }
                "the one named is no active one of yours in this workspace"
            }
        };
        Err(invalid(format!(
            "The provider {provider} needs an App's connection, named by its id as `connection`, and {why}. Nothing was sent. {}",
            fitting(&mine)
        )))
    }
}
