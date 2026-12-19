//! The Ed448 key a validator registered on L1, as the v2 validators response reports it.
//!
//! v1 writes the 57 bytes L1 stores as `0x` hex; v2 writes the key in its tagged form. A stake table
//! names a validator in a post-quantum epoch by the pair of its SLH-DSA and Ed448 keys, so a client
//! needs both keys to match the validator to its consensus key.

use alloy::primitives::{Address, U256};
use espresso_api::proto;
use espresso_types::v0_3::{AuthenticatedValidator, RegisteredValidator};
use hotshot_contract_adapter::stake_table::{Ed448KeyBytes, SlhDsaKeyBytes};
use hotshot_types::{
    addr::NetAddr,
    ed448::Ed448PubKey,
    light_client::StateVerKey,
    signature_key::BLSPubKey,
    slh_dsa::SlhDsaPubKey,
    traits::signature_key::{SchemeId, SignatureKey, StateSignatureKey},
    x25519,
};
use serde_json::{Value, json};
use tagged_base64::TaggedBase64;

const SLH_DSA_KEY: [u8; 32] = [0x5a; 32];
const ED448_KEY: [u8; Ed448PubKey::LEN] = [0x6b; Ed448PubKey::LEN];

#[test]
fn ed448_public_key_is_the_tagged_form_of_the_key() {
    let key = Ed448PubKey::try_from(&ED448_KEY[..]).unwrap();

    let proto = proto::Ed448PublicKey::from(key);

    assert_eq!(proto.key, key.to_string());
    assert_eq!(
        TaggedBase64::parse(&proto.key).unwrap().tag(),
        Ed448PubKey::TAG
    );
}

#[test]
fn v2_validator_writes_the_ed448_key_in_its_tagged_form() {
    let json = |key| serde_json::to_value(proto::Validator::from(validator(1, None, key))).unwrap();
    let (mut with_key, without_key) = (json(Some(ED448_KEY)), json(None));

    assert_eq!(without_key.get("ed448Key"), None);
    let key = with_key.as_object_mut().unwrap().remove("ed448Key");
    let tagged = Ed448PubKey::try_from(&ED448_KEY[..]).unwrap().to_string();
    assert_eq!(key, Some(json!({ "key": tagged })));
    // Registering a key changes no other field.
    assert_eq!(with_key, without_key);
}

#[test]
fn v2_ed448_key_holds_the_bytes_v1_writes_as_hex() {
    let validator = validator(1, None, Some(ED448_KEY));

    let v1 = serde_json::to_value(&validator).unwrap();
    let v2 = serde_json::to_value(proto::Validator::from(validator)).unwrap();

    let v1_bytes = alloy::hex::decode(v1["ed448_key"].as_str().unwrap()).unwrap();
    assert_eq!(tagged_key(&v2, "ed448Key").value(), v1_bytes);
}

#[test]
fn v2_validator_reports_its_slh_dsa_and_ed448_keys_independently() {
    for (slh_dsa_key, ed448_key) in [(Some(SLH_DSA_KEY), None), (None, Some(ED448_KEY))] {
        let v2 = serde_json::to_value(proto::Validator::from(validator(1, slh_dsa_key, ed448_key)))
            .unwrap();

        let slh_dsa = slh_dsa_key.map(|key| SlhDsaPubKey::try_from(&key[..]).unwrap().to_string());
        let ed448 = ed448_key.map(|key| Ed448PubKey::try_from(&key[..]).unwrap().to_string());
        assert_eq!(
            v2.get("slhDsaKey"),
            slh_dsa.map(|key| json!({ "key": key })).as_ref()
        );
        assert_eq!(
            v2.get("ed448Key"),
            ed448.map(|key| json!({ "key": key })).as_ref()
        );
    }
}

#[test]
fn v2_consensus_key_of_a_validator_is_its_slh_dsa_key_then_its_ed448_key() {
    let validator = validator(1, Some(SLH_DSA_KEY), Some(ED448_KEY));

    let v2 = serde_json::to_value(proto::Validator::from(validator.clone())).unwrap();
    let consensus_key = AuthenticatedValidator::try_from(validator)
        .unwrap()
        .consensus_key(SchemeId::SlhDsa)
        .unwrap();
    let consensus_key =
        TaggedBase64::parse(&proto::ConsensusPublicKey::from(consensus_key).key).unwrap();

    let pair = [
        tagged_key(&v2, "slhDsaKey").value(),
        tagged_key(&v2, "ed448Key").value(),
    ]
    .concat();
    assert_eq!(consensus_key.value(), pair);
}

/// An authenticated validator with every optional field but the post-quantum keys set.
fn validator(
    seed: u8,
    slh_dsa_key: Option<[u8; 32]>,
    ed448_key: Option<[u8; Ed448PubKey::LEN]>,
) -> RegisteredValidator<BLSPubKey> {
    RegisteredValidator {
        account: Address::repeat_byte(seed),
        stake_table_key: Some(BLSPubKey::generated_from_seed_indexed([seed; 32], 0).0),
        state_ver_key: Some(StateVerKey::generated_from_seed_indexed([seed; 32], 0).0),
        stake: U256::from(1000),
        commission: 500,
        delegators: [(Address::repeat_byte(seed + 100), U256::from(1000))].into(),
        authenticated: true,
        x25519_key: Some(
            x25519::Keypair::generated_from_seed_indexed([seed; 32], 0)
                .unwrap()
                .public_key(),
        ),
        p2p_addr: Some(NetAddr::named(
            format!("validator-{seed}.example.com"),
            9000,
        )),
        slh_dsa_key: slh_dsa_key.map(SlhDsaKeyBytes::from),
        ed448_key: ed448_key.map(Ed448KeyBytes::from),
    }
}

/// The key v2 writes in `field` of `validator`, parsed from its tagged form.
fn tagged_key(validator: &Value, field: &str) -> TaggedBase64 {
    let key = validator[field]["key"]
        .as_str()
        .unwrap_or_else(|| panic!("no {field} in {validator}"));
    TaggedBase64::parse(key).unwrap()
}
