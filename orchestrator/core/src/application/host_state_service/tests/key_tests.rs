// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a hub is given as a spoke's key: a private key, or nothing.

use super::*;

async fn given(value: &str) -> Value {
    let tenant = TenantId::new("t-465fa94f-36a6-464b-b82d-88f2bc07b03e").unwrap();
    let w = world();
    let hub = hub_edge(&tenant, &[crate::domain::edge_spoke::SSH_HUB_CAPABILITY]);
    w.edges.upsert(&hub).await.unwrap();
    let spoke = register_spoke(&w, &tenant, hub.node_id).await;
    spoke_access(&spoke, value)["private_key"].clone()
}

#[tokio::test]
async fn a_hub_is_given_a_spokes_key_in_every_form_it_can_read() {
    for kind in ["OPENSSH ", "RSA ", "EC ", "ENCRYPTED ", ""] {
        let key =
            format!("-----BEGIN {kind}PRIVATE KEY-----\nTWs3\n-----END {kind}PRIVATE KEY-----\n");
        assert_eq!(given(&key).await, key.as_str(), "{kind:?}");
    }
    let putty = "PuTTY-User-Key-File-3: ssh-ed25519\nEncryption: none\n";
    assert_eq!(given(putty).await, putty);
}

#[tokio::test]
async fn a_hub_is_given_no_value_that_is_not_a_private_key() {
    for value in [
        "Mk7-a-token",
        "",
        "-----BEGIN CERTIFICATE-----\nTWs3\n-----END CERTIFICATE-----\n",
        "-----BEGIN PUBLIC KEY-----\nTWs3\n-----END PUBLIC KEY-----\n",
    ] {
        assert_eq!(given(value).await, "", "{value:?}");
    }
}
