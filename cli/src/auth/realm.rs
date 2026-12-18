// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The Keycloak realm a CLI session signs in on: a person's (the default),
//! where their own and their teams' workspaces are, or an operator's
//! (`aegis auth login --operator`).

/// The realm `aegis auth login` signs in on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Realm {
    /// `zaru-consumer`: a person, acting in their own workspace or a team's.
    Person,
    /// `aegis-system`: a platform operator.
    Operator,
}

impl Realm {
    /// The realm `aegis auth login` uses: the person's unless `--operator`.
    pub fn for_login(operator: bool) -> Self {
        if operator {
            Self::Operator
        } else {
            Self::Person
        }
    }

    /// The realm's Keycloak name.
    pub fn slug(self) -> &'static str {
        match self {
            Self::Person => "zaru-consumer",
            Self::Operator => "aegis-system",
        }
    }

    /// The realm a stored profile names; a name of neither realm is
    /// refused, never read as one of them.
    pub fn from_slug(slug: &str) -> anyhow::Result<Self> {
        match slug {
            "zaru-consumer" => Ok(Self::Person),
            "aegis-system" => Ok(Self::Operator),
            other => anyhow::bail!(
                "The stored session names the realm {other:?}, which the CLI does not sign in on. Run 'aegis auth login' again."
            ),
        }
    }

    /// The profile name a login stores its session under: the environment,
    /// and for an operator the environment with `:operator`, so a person's
    /// and an operator's sessions on one environment are kept apart.
    pub fn profile_name(self, env: &str) -> String {
        match self {
            Self::Person => env.to_string(),
            Self::Operator => format!("{env}:operator"),
        }
    }
}

/// The OpenID Connect endpoints of `realm` under the auth server
/// `auth_origin` (`https://auth.<env>`).
pub fn oidc_base(auth_origin: &str, realm: Realm) -> String {
    format!(
        "{}/realms/{}/protocol/openid-connect",
        auth_origin.trim_end_matches('/'),
        realm.slug()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_signs_a_person_in_on_the_consumer_realm_and_an_operator_on_the_system_realm() {
        assert_eq!(Realm::for_login(false).slug(), "zaru-consumer");
        assert_eq!(Realm::for_login(true).slug(), "aegis-system");
    }

    #[test]
    fn the_endpoints_are_the_realms_own() {
        assert_eq!(
            oidc_base("https://auth.myzaru.com", Realm::Person),
            "https://auth.myzaru.com/realms/zaru-consumer/protocol/openid-connect"
        );
        assert_eq!(
            oidc_base("https://auth.myzaru.com/", Realm::Operator),
            "https://auth.myzaru.com/realms/aegis-system/protocol/openid-connect"
        );
    }

    #[test]
    fn a_realm_of_neither_kind_is_refused() {
        assert!(Realm::from_slug("master").is_err());
        assert_eq!(Realm::from_slug("aegis-system").unwrap(), Realm::Operator);
    }

    #[test]
    fn a_persons_and_an_operators_sessions_are_stored_apart() {
        assert_ne!(
            Realm::Person.profile_name("myzaru.com"),
            Realm::Operator.profile_name("myzaru.com")
        );
    }
}
