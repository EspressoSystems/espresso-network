//! How `status/keys` names the node's Ed448 key, on v1 and v2.
//!
//! A node names itself in post-quantum epochs by the pair of its SLH-DSA and Ed448 keys, but it can
//! load either secret without the other, so each key is reported on its own. v1 writes `null` for a
//! key the node lacks, and v2 leaves the field out.

use alloy::primitives::Address;
use espresso_api::{proto, v1::status::NodePublicKeys};
use hotshot_types::{
    addr::NetAddr, ed448::Ed448PubKey, light_client::StateKeyPair, signature_key::BLSPubKey,
    slh_dsa::SlhDsaPubKey, traits::signature_key::SignatureKey, x25519,
};
use serde_json::json;

#[test]
fn v2_keys_name_the_ed448_key_as_v1_does() {
    let keys = NodePublicKeys {
        ed448_key: Some(ed448_key()),
        ..keys()
    };

    let v1 = serde_json::to_value(&keys).unwrap();
    let v2 = serde_json::to_value(proto::NodeKeysResponse::from(keys.clone())).unwrap();

    assert_eq!(v1["ed448_key"], ed448_key().to_string());
    assert_eq!(v2["ed448Key"], json!({"key": v1["ed448_key"]}));
    assert_eq!(serde_json::from_value::<NodePublicKeys>(v1).unwrap(), keys);
}

#[test]
fn keys_report_the_slh_dsa_and_ed448_keys_independently() {
    for (slh_dsa_key, ed448_key) in [(Some(slh_dsa_key()), None), (None, Some(ed448_key()))] {
        let keys = NodePublicKeys {
            slh_dsa_key,
            ed448_key,
            ..keys()
        };

        let v1 = serde_json::to_value(&keys).unwrap();
        let v2 = serde_json::to_value(proto::NodeKeysResponse::from(keys)).unwrap();

        let slh_dsa_key = slh_dsa_key.map(|key| key.to_string());
        let ed448_key = ed448_key.map(|key| key.to_string());
        assert_eq!(v1["slh_dsa_key"], json!(slh_dsa_key));
        assert_eq!(v1["ed448_key"], json!(ed448_key));
        assert_eq!(
            v2.get("slhDsaKey"),
            slh_dsa_key.map(|key| json!({"key": key})).as_ref()
        );
        assert_eq!(
            v2.get("ed448Key"),
            ed448_key.map(|key| json!({"key": key})).as_ref()
        );
    }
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

fn ed448_key() -> Ed448PubKey {
    Ed448PubKey::try_from(&[8; Ed448PubKey::LEN][..]).unwrap()
}
