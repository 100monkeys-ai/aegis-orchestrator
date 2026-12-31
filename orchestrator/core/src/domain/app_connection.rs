// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A connection that holds an App's key (AEGIS ADR-157, Update of 2026-12-30,
//! R12): whose App and which installation it is for, and the rights a provider
//! registration asks for its short-lived tokens. The key itself is only ever
//! in the vault.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::domain::credential::CredentialBindingId;

/// The most digits an id has.
const MAX_DIGITS: usize = 20;

/// What a connection says of its App. Neither id is a secret.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppSettings {
    pub app_id: String,
    pub installation_id: String,
}

impl AppSettings {
    /// Both stand in the address a token is asked at, so they are digits only.
    pub fn checked(app_id: &str, installation_id: &str) -> Result<Self, String> {
        for (name, id) in [("app_id", app_id), ("installation_id", installation_id)] {
            let digits = !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit());
            if !digits || id.len() > MAX_DIGITS {
                return Err(format!(
                    "{name} must be the number the provider gives, 1 to {MAX_DIGITS} digits and nothing else"
                ));
            }
        }
        Ok(Self {
            app_id: app_id.to_string(),
            installation_id: installation_id.to_string(),
        })
    }

    /// How a card names them, after the connection's label.
    fn said(&self) -> String {
        format!(
            "(App {}, installation {})",
            self.app_id, self.installation_id
        )
    }

    /// Whether `shown`, an [`AppConnection::shown`], was said of these. The
    /// label before them may be another one by now.
    pub fn are_shown_by(&self, shown: &str) -> bool {
        shown.ends_with(&self.said())
    }
}

/// One person's connection of an App, as a plan or an apply names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppConnection {
    pub id: CredentialBindingId,
    pub label: String,
    pub settings: AppSettings,
}

impl AppConnection {
    /// What a person reads of it on a card.
    pub fn shown(&self) -> String {
        format!("{} {}", self.label, self.settings.said())
    }

    /// `calls`, the digest of an apply's calls, made with this connection. A
    /// new key for the same App and installation changes nothing in it.
    pub fn covering(&self, calls: &str) -> String {
        let covered = json!([
            calls,
            self.id.0,
            self.settings.app_id,
            self.settings.installation_id
        ]);
        crate::domain::run_tree::sha256_hex(covered.to_string().as_bytes())
    }
}

/// The one repository a token is asked for, as a state names it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AppRepository {
    pub owner: String,
    pub name: String,
}

impl AppRepository {
    /// How the provider names it among all of them.
    pub fn full_name(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
}

/// The connections a person could have named, for a refusal.
pub fn fitting(apps: &[AppConnection]) -> String {
    if apps.is_empty() {
        return "You have none in this workspace that would fit; one stored in another workspace serves only there."
            .to_string();
    }
    let all: Vec<String> = apps
        .iter()
        .map(|app| format!("{} ({})", app.label, app.id.0))
        .collect();
    format!("Yours that would fit: {}.", all.join(", "))
}

/// The rights a registration asks for its tokens, each by the provider's own
/// name: those of a plan and those of an apply.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppRights {
    #[serde(default)]
    pub read: BTreeMap<String, String>,
    /// Also what an apply reads: it makes all its calls with one token.
    #[serde(default)]
    pub write: BTreeMap<String, String>,
}

impl AppRights {
    pub fn of(&self, plan: bool) -> &BTreeMap<String, String> {
        if plan {
            &self.read
        } else {
            &self.write
        }
    }

    /// Every problem with them, or none.
    pub fn problems(&self) -> Vec<String> {
        let mut p = Vec::new();
        for (which, rights, levels) in [
            ("rights.read", &self.read, &["read"][..]),
            ("rights.write", &self.write, &["read", "write"][..]),
        ] {
            // The provider reads none asked for as all the App has.
            if rights.is_empty() {
                p.push(format!("{which} must name at least one right"));
            }
            for (name, level) in rights {
                let named = !name.is_empty()
                    && name.len() <= 63
                    && name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
                if !named {
                    p.push(format!(
                        "{which}: {name:?} must be a right's name: lowercase letters and '_'"
                    ));
                }
                if !levels.contains(&level.as_str()) {
                    p.push(format!(
                        "{which}: {name} is {level:?}, and it can only {}",
                        levels.join(" or ")
                    ));
                }
            }
        }
        for name in self
            .read
            .keys()
            .filter(|name| !self.write.contains_key(*name))
        {
            p.push(format!(
                "rights.write must hold {name} too, because an apply reads before it writes"
            ));
        }
        p
    }
}
