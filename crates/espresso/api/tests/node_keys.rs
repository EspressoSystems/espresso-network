//! How `status/keys` names the node's keys, on v1 and v2.
//!
//! A node that has loaded an SLH-DSA secret also names its SLH-DSA key. v1 writes `null` for a node
//! without one, as it does for the other keys a node can lack, and v2 leaves the field out.

use alloy::primitives::Address;
use espresso_api::{proto, v1::status::NodePublicKeys};
use espresso_types::PubKey;
use hotshot_types::{
    addr::NetAddr, ed448::Ed448PubKey, hybrid::HybridPubKey, light_client::StateKeyPair,
    signature_key::BLSPubKey, slh_dsa::SlhDsaPubKey, traits::signature_key::SignatureKey, x25519,
};
use serde_json::json;

#[test]
fn v1_keys_without_an_slh_dsa_key_write_null() {
    let keys = keys();

    let mut json = serde_json::to_value(&keys).unwrap();

    assert_eq!(
        json,
        json!({
            "eth_account": "0xabababababababababababababababababababab",
            "consensus_key": keys.consensus_key.to_string(),
            "state_ver_key": keys.state_ver_key.to_string(),
            "x25519_key": keys.x25519_key.unwrap().to_string(),
            "p2p_addr": "node.example.com:9977",
            "slh_dsa_key": null,
            "ed448_key": null,
        })
    );
    // A node that predates the keys answers without the fields, and a client must still read it.
    json.as_object_mut().unwrap().remove("slh_dsa_key");
    json.as_object_mut().unwrap().remove("ed448_key");
    assert_eq!(
        serde_json::from_value::<NodePublicKeys>(json).unwrap(),
        keys
    );
}

#[test]
fn v1_keys_name_the_slh_dsa_key_in_its_tagged_form() {
    let key = slh_dsa_key();
    let keys = NodePublicKeys {
        slh_dsa_key: Some(key),
        ..keys()
    };

    let json = serde_json::to_value(&keys).unwrap();

    assert_eq!(json["slh_dsa_key"], key.to_string());
    assert_eq!(json["consensus_key"], keys.consensus_key.to_string());
    assert_eq!(
        serde_json::from_value::<NodePublicKeys>(json).unwrap(),
        keys
    );
}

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

#[test]
fn v2_keys_name_the_slh_dsa_key_as_v1_does() {
    let keys = NodePublicKeys {
        slh_dsa_key: Some(slh_dsa_key()),
        ..keys()
    };

    let v1 = serde_json::to_value(&keys).unwrap();
    let v2 = serde_json::to_value(proto::NodeKeysResponse::from(keys.clone())).unwrap();

    assert_eq!(v2["slhDsaKey"], json!({"key": v1["slh_dsa_key"]}));
    assert_eq!(v2["consensusKey"], json!({"key": v1["consensus_key"]}));
}

#[test]
fn v2_consensus_key_is_unset_for_a_key_that_is_not_bls() {
    let keys = NodePublicKeys {
        consensus_key: PubKey::SlhDsa(HybridPubKey::new(
            slh_dsa_key(),
            Ed448PubKey::try_from(&[8; Ed448PubKey::LEN][..]).unwrap(),
        )),
        ..keys()
    };

    let response = proto::NodeKeysResponse::from(keys);

    assert_eq!(response.consensus_key, None);
}

/// The keys of a registered node with every optional key but the SLH-DSA and Ed448 keys.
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
        slh_dsa_key: None,
        ed448_key: None,
    }
}

fn slh_dsa_key() -> SlhDsaPubKey {
    SlhDsaPubKey::try_from(&[7; 32][..]).unwrap()
}
