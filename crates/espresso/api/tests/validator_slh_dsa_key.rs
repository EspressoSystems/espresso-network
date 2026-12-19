//! The SLH-DSA key a validator registered on L1, as the validators responses report it.
//!
//! v1 serves the validator record through serde, which writes the 32 bytes L1 stores as `0x` hex.
//! v2 writes the key in its tagged form, whose bytes open the post-quantum key a stake table names
//! the validator by. A validator without a key keeps every field it had.

use std::collections::BTreeSet;

use alloy::primitives::{Address, U256};
use espresso_api::proto;
use espresso_types::{
    PubKey,
    v0_3::{AuthenticatedValidator, RegisteredValidator},
};
use hotshot_contract_adapter::stake_table::SlhDsaKeyBytes;
use hotshot_types::{
    addr::NetAddr,
    ed448::Ed448PubKey,
    hybrid::HybridPubKey,
    light_client::StateVerKey,
    signature_key::BLSPubKey,
    slh_dsa::SlhDsaPubKey,
    traits::signature_key::{SignatureKey, StateSignatureKey},
    x25519,
};
use indexmap::IndexMap;
use serde_json::{Value, json};
use tagged_base64::TaggedBase64;

const KEY: [u8; 32] = [0x5a; 32];

/// What `node/validators/{epoch}` serves, and what node-metrics reads it into.
type V1Validators = IndexMap<Address, AuthenticatedValidator<BLSPubKey>>;

#[test]
fn v1_validators_write_the_key_as_hex_and_null_without_one() {
    let response: V1Validators = [validator(1, Some(KEY)), validator(2, None)]
        .into_iter()
        .map(|v| (v.account, AuthenticatedValidator::try_from(v).unwrap()))
        .collect();

    let json = serde_json::to_value(&response).unwrap();

    assert_eq!(json[account(1)]["slh_dsa_key"], json!(hex(KEY)));
    assert_eq!(json[account(2)]["slh_dsa_key"], Value::Null);
    assert_eq!(
        serde_json::from_value::<V1Validators>(json).unwrap(),
        response
    );
}

#[test]
fn v1_key_is_the_one_new_field_of_a_validator() {
    let json = |key| serde_json::to_value(validator(1, key)).unwrap();
    let (mut with_key, without_key) = (json(Some(KEY)), json(None));

    let fields: BTreeSet<&str> = without_key
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    let before_the_key = [
        "account",
        "stake_table_key",
        "state_ver_key",
        "stake",
        "commission",
        "delegators",
        "authenticated",
        "x25519_key",
        "p2p_addr",
    ];
    assert_eq!(
        fields,
        BTreeSet::from_iter(
            before_the_key
                .into_iter()
                .chain(["slh_dsa_key", "ed448_key"])
        )
    );
    // Registering a key changes no other field.
    with_key["slh_dsa_key"] = Value::Null;
    assert_eq!(with_key, without_key);
}

#[test]
fn v2_key_is_tagged_base64_and_absent_without_one() {
    let json = |key| serde_json::to_value(proto::Validator::from(validator(1, key))).unwrap();
    let (mut with_key, without_key) = (json(Some(KEY)), json(None));

    assert_eq!(without_key.get("slhDsaKey"), None);
    let key = with_key.as_object_mut().unwrap().remove("slhDsaKey");
    let slh_dsa_key = SlhDsaPubKey::try_from(&KEY[..]).unwrap();
    let tagged = slh_dsa_key.to_string();
    assert_eq!(key, Some(json!({ "key": tagged })));
    // A stake table names the validator by the pair of this key and its Ed448 key, whose bytes
    // start with this key's, so a client can match the two.
    let ed448_key = Ed448PubKey::try_from(&[0x6b; Ed448PubKey::LEN][..]).unwrap();
    let consensus_key =
        proto::ConsensusPublicKey::from(PubKey::from(HybridPubKey::new(slh_dsa_key, ed448_key)));
    let consensus_key = TaggedBase64::parse(&consensus_key.key).unwrap();
    assert_eq!(consensus_key.value()[..KEY.len()], KEY);
    // Registering a key changes no other field.
    assert_eq!(with_key, without_key);
}

/// An authenticated validator with every optional field but the SLH-DSA key set.
fn validator(seed: u8, slh_dsa_key: Option<[u8; 32]>) -> RegisteredValidator<BLSPubKey> {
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
        ed448_key: None,
    }
}

/// The JSON key v1 gives `Address::repeat_byte(seed)`.
fn account(seed: u8) -> String {
    format!("{:#x}", Address::repeat_byte(seed))
}

fn hex(bytes: [u8; 32]) -> String {
    format!("0x{}", alloy::hex::encode(bytes))
}
