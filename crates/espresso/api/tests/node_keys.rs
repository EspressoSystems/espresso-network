//! How `status/keys` names the node's keys, on v1 and v2.

use alloy::primitives::Address;
use espresso_api::{proto, v1::status::NodePublicKeys};
use hotshot_types::{
    addr::NetAddr, light_client::StateKeyPair, signature_key::BLSPubKey,
    traits::signature_key::SignatureKey, x25519,
};
use serde_json::json;

#[test]
fn v2_keys_render_each_key_in_its_tagged_form() {
    let keys = keys();

    let response = serde_json::to_value(proto::NodeKeysResponse::from(keys.clone())).unwrap();

    assert_eq!(
        response,
        json!({
            "ethAccount": "0xabababababababababababababababababababab",
            "consensusKey": {"key": keys.consensus_key.to_string()},
            "stateVerKey": {"key": keys.state_ver_key.to_string()},
            "x25519Key": keys.x25519_key.unwrap().to_string(),
            "p2pAddr": "node.example.com:9977",
        })
    );
}

#[test]
fn v2_keys_omit_what_the_node_lacks() {
    let keys = NodePublicKeys {
        eth_account: None,
        x25519_key: None,
        p2p_addr: None,
        ..keys()
    };

    let response = serde_json::to_value(proto::NodeKeysResponse::from(keys.clone())).unwrap();

    assert_eq!(
        response,
        json!({
            "consensusKey": {"key": keys.consensus_key.to_string()},
            "stateVerKey": {"key": keys.state_ver_key.to_string()},
        })
    );
}

/// The keys of a registered node with every optional key set.
fn keys() -> NodePublicKeys {
    NodePublicKeys {
        eth_account: Some(Address::repeat_byte(0xab)),
        consensus_key: BLSPubKey::generated_from_seed_indexed([1; 32], 0).0.into(),
        state_ver_key: StateKeyPair::generate_from_seed_indexed([2; 32], 0).ver_key(),
        x25519_key: Some(
            x25519::Keypair::generated_from_seed_indexed([3; 32], 0)
                .unwrap()
                .public_key(),
        ),
        p2p_addr: Some("node.example.com:9977".parse::<NetAddr>().unwrap()),
    }
}
