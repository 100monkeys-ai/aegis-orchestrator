// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: MIT
//! The service token's claims, the act token's, and the key binding.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// The JWT header `typ` of a service token. A receiver accepts no other
/// `typ` as a service token, and no service token as anything else.
pub const SERVICE_TOKEN_TYP: &str = "seal-service+jwt";

/// `aud`: one receiving service or several.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Audience {
    One(String),
    Many(Vec<String>),
}

impl Audience {
    /// Whether the token names `receiver` among its audiences.
    pub fn names(&self, receiver: &str) -> bool {
        match self {
            Audience::One(one) => one == receiver,
            Audience::Many(many) => many.iter().any(|a| a == receiver),
        }
    }

    pub fn to_vec(&self) -> Vec<String> {
        match self {
            Audience::One(one) => vec![one.clone()],
            Audience::Many(many) => many.clone(),
        }
    }
}

/// `cnf` (RFC 7800): the key the token is bound to, by its RFC 7638
/// thumbprint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Confirmation {
    pub jkt: String,
}

/// A service token's claims (RFC Appendix G.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceClaims {
    /// The issuer's origin.
    pub iss: String,
    /// `svc:<service>/<instance>`.
    pub sub: String,
    /// The receiving services.
    pub aud: Audience,
    /// What the service is: `orchestrator`, `gateway`, `zaru`, `cortex`,
    /// `node`, `edge` or `worker`.
    pub role: String,
    pub cnf: Confirmation,
    /// The tenant, for a tenant-bound service (an edge daemon) only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tid: Option<String>,
    pub iat: i64,
    pub exp: i64,
    pub jti: String,
}

/// What a receiver reads from a run's own security token presented as
/// `act_token`: who the run acts for, and which run it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActClaims {
    pub iss: String,
    /// The run's principal.
    pub sub: String,
    /// The run.
    pub exec_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    /// The person who started the run, where the issuer recorded one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub act_sub: Option<String>,
    pub exp: i64,
}

/// The RFC 7638 thumbprint of an Ed25519 public key: SHA-256 over
/// `{"crv":"Ed25519","kty":"OKP","x":"<key>"}`, unpadded base64url. A
/// service token's `cnf.jkt` is this of the key it is bound to.
pub fn ed25519_thumbprint(public_key: &[u8; 32]) -> String {
    let x = URL_SAFE_NO_PAD.encode(public_key);
    let members = format!(r#"{{"crv":"Ed25519","kty":"OKP","x":"{x}"}}"#);
    URL_SAFE_NO_PAD.encode(Sha256::digest(members.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 8037 Appendix A.3: the thumbprint of its Ed25519 example key.
    #[test]
    fn the_thumbprint_is_rfc_8037s() {
        let x = URL_SAFE_NO_PAD
            .decode("11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo")
            .unwrap();
        let key: [u8; 32] = x.try_into().unwrap();
        assert_eq!(
            ed25519_thumbprint(&key),
            "kPrK_qmxVWaYVA9wwBF6Iuo3vVzz7TxHCTwXBygrS4k"
        );
    }

    #[test]
    fn an_audience_is_one_or_many() {
        let one: Audience = serde_json::from_str(r#""orchestrator""#).unwrap();
        let many: Audience = serde_json::from_str(r#"["gateway","orchestrator"]"#).unwrap();
        assert!(one.names("orchestrator") && many.names("orchestrator"));
        assert!(!one.names("gateway"));
    }
}
