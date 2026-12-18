//! The SLH-DSA key of a registered validator: its encodings, its commitment, and the
//! eligibility rule that needs it from `SLH_DSA_VERSION` on.
//!
//! Validators and stake tables stored or hashed before the key existed must keep their bytes
//! and hashes, so the tests also check every encoding without a key against today's.

use std::collections::HashSet;

use alloy::primitives::{Address, U256};
use alloy_rlp::{Decodable, Encodable};
use committable::Committable;
use espresso_types::{
    RegisteredValidatorMap, StakeTableState, ValidatorSet,
    v0_3::{AuthenticatedValidator, IneligibleValidator, RegisteredValidator},
};
use hotshot_contract_adapter::stake_table::{Ed448KeyBytes, SlhDsaKeyBytes};
use hotshot_types::{
    addr::NetAddr,
    light_client::StateVerKey,
    signature_key::BLSPubKey,
    traits::signature_key::{SignatureKey, StateSignatureKey},
    x25519,
};
use versions::{MAX_SUPPORTED_VERSION, NEW_PROTOCOL_VERSION, SLH_DSA_VERSION, Version, version};

/// RLP of `RegisteredValidator`s from before the key existed, as the reference tests pin them.
const REFERENCE_RLP: [&str; 2] = [
    "espresso_types__reference_tests__registered_validator.snap.bin",
    "espresso_types__reference_tests__registered_validator_empty.snap.bin",
];

#[test]
fn commitment_includes_slh_dsa_key() {
    for authenticated in [true, false] {
        let without_key = RegisteredValidator {
            authenticated,
            ..validator(1)
        };
        let with_key = with_slh_dsa_key(without_key.clone(), 1);
        let with_other_key = with_slh_dsa_key(without_key.clone(), 2);

        let commitments = [
            without_key.commit(),
            with_key.commit(),
            with_other_key.commit(),
        ];
        assert_ne!(
            commitments[0], commitments[1],
            "authenticated: {authenticated}"
        );
        assert_ne!(
            commitments[0], commitments[2],
            "authenticated: {authenticated}"
        );
        assert_ne!(
            commitments[1], commitments[2],
            "authenticated: {authenticated}"
        );
    }
}

#[test]
fn rlp_without_slh_dsa_key_keeps_reference_bytes() {
    for file in REFERENCE_RLP {
        let bytes = reference_rlp(file);
        let decoded = decode_rlp(&bytes);
        assert_eq!(decoded.slh_dsa_key, None, "{file}");
        assert_eq!(encode_rlp(&decoded), bytes, "{file}");

        let with_key = with_slh_dsa_key(decoded, 3);
        assert_ne!(encode_rlp(&with_key), bytes, "{file}");
    }
}

#[test]
fn rlp_round_trips_slh_dsa_key() {
    // A validator with every optional field set, and one with only the SLH-DSA key, so that the
    // key also round-trips behind optional fields that are not set.
    let only_key = RegisteredValidator {
        stake_table_key: None,
        state_ver_key: None,
        authenticated: false,
        x25519_key: None,
        p2p_addr: None,
        ..validator(4)
    };
    for v in [validator(5), only_key] {
        let v = with_slh_dsa_key(v, 4);
        let bytes = encode_rlp(&v);
        assert_eq!(bytes.len(), v.length());
        assert_eq!(decode_rlp(&bytes), v);
    }
}

#[test]
fn rlp_stores_the_raw_slh_dsa_key() {
    // The key is the last RLP field: an RLP string of the 32 bytes L1 stores, with no other
    // framing.
    let key = [0x5a; 32];
    let bytes = encode_rlp(&RegisteredValidator {
        slh_dsa_key: Some(SlhDsaKeyBytes::from(key)),
        ..validator(14)
    });
    let mut expected = vec![0x80 + 32];
    expected.extend_from_slice(&key);
    assert!(bytes.ends_with(&expected), "{bytes:02x?}");
}

#[test]
fn rlp_with_a_wrong_length_slh_dsa_key_is_rejected() {
    // A validator's RLP with a 31-byte string appended as the SLH-DSA key.
    let without_key = encode_rlp(&validator(15));
    let mut buf = without_key.as_slice();
    let header = alloy_rlp::Header::decode(&mut buf).unwrap();
    assert!(header.list);
    let mut payload = buf[..header.payload_length].to_vec();
    [15u8; 31].as_slice().encode(&mut payload);
    let mut bytes = vec![];
    alloy_rlp::Header {
        list: true,
        payload_length: payload.len(),
    }
    .encode(&mut bytes);
    bytes.extend_from_slice(&payload);

    assert!(RegisteredValidator::<BLSPubKey>::decode(&mut bytes.as_slice()).is_err());
}

#[test]
fn json_keeps_slh_dsa_key_and_reads_json_without_it() {
    // JSON stored or served before the key existed has no `slh_dsa_key` field.
    let without_key = validator(6);
    let mut old_json = serde_json::to_value(&without_key).unwrap();
    old_json.as_object_mut().unwrap().remove("slh_dsa_key");
    let decoded: RegisteredValidator<BLSPubKey> = serde_json::from_value(old_json).unwrap();
    assert_eq!(decoded, without_key);

    let with_key = with_slh_dsa_key(validator(6), 6);
    let json = serde_json::to_string(&with_key).unwrap();
    let decoded: RegisteredValidator<BLSPubKey> = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, with_key);
}

#[test]
fn bincode_round_trips_slh_dsa_key() {
    let with_key = with_slh_dsa_key(validator(7), 7);
    let bytes = bincode::serialize(&with_key).unwrap();
    let decoded: RegisteredValidator<BLSPubKey> = bincode::deserialize(&bytes).unwrap();
    assert_eq!(decoded, with_key);
}

#[test]
fn ensure_eligible_requires_slh_dsa_key_from_slh_dsa_version() {
    for protocol_version in [SLH_DSA_VERSION, version(0, 9)] {
        let without_key = authenticated(validator(8));
        let result = without_key.ensure_eligible(protocol_version);
        assert!(
            matches!(result, Err(IneligibleValidator::MissingSlhDsaKey)),
            "version {protocol_version}: expected MissingSlhDsaKey, got {result:?}"
        );

        let with_key = authenticated(with_ed448_key(with_slh_dsa_key(validator(8), 8), 8));
        let result = with_key.ensure_eligible(protocol_version);
        assert!(
            result.is_ok(),
            "version {protocol_version}: expected Ok, got {result:?}"
        );
    }
}

#[test]
fn ensure_eligible_below_slh_dsa_version_needs_no_slh_dsa_key() {
    let versions = [NEW_PROTOCOL_VERSION, MAX_SUPPORTED_VERSION];
    for protocol_version in versions {
        let result = authenticated(validator(9)).ensure_eligible(protocol_version);
        assert!(
            result.is_ok(),
            "version {protocol_version}, without key: expected Ok, got {result:?}"
        );
    }
    for protocol_version in versions {
        let result =
            authenticated(with_slh_dsa_key(validator(9), 9)).ensure_eligible(protocol_version);
        assert!(
            result.is_ok(),
            "version {protocol_version}, with key: expected Ok, got {result:?}"
        );
    }
}

#[test]
fn ensure_eligible_before_new_protocol_needs_no_network_info_nor_slh_dsa_key() {
    let protocol_version = version(0, 5);
    let bare = RegisteredValidator {
        x25519_key: None,
        p2p_addr: None,
        ..validator(10)
    };
    let result = authenticated(bare.clone()).ensure_eligible(protocol_version);
    assert!(result.is_ok(), "without key: expected Ok, got {result:?}");

    let result = authenticated(with_slh_dsa_key(bare, 10)).ensure_eligible(protocol_version);
    assert!(result.is_ok(), "with key: expected Ok, got {result:?}");
}

#[test]
fn ensure_eligible_at_slh_dsa_version_keeps_the_network_info_rules() {
    let with_key = with_ed448_key(with_slh_dsa_key(validator(11), 11), 11);

    let no_x25519 = RegisteredValidator {
        x25519_key: None,
        ..with_key.clone()
    };
    let result = authenticated(no_x25519).ensure_eligible(SLH_DSA_VERSION);
    assert!(
        matches!(result, Err(IneligibleValidator::MissingX25519Key)),
        "expected MissingX25519Key, got {result:?}"
    );

    let no_p2p = RegisteredValidator {
        p2p_addr: None,
        ..with_key.clone()
    };
    let result = authenticated(no_p2p).ensure_eligible(SLH_DSA_VERSION);
    assert!(
        matches!(result, Err(IneligibleValidator::MissingP2pAddr)),
        "expected MissingP2pAddr, got {result:?}"
    );

    let invalid_p2p = RegisteredValidator {
        p2p_addr: Some(NetAddr::named("not a host", 9000)),
        ..with_key
    };
    let result = authenticated(invalid_p2p).ensure_eligible(SLH_DSA_VERSION);
    assert!(
        matches!(result, Err(IneligibleValidator::InvalidP2pAddr { .. })),
        "expected InvalidP2pAddr, got {result:?}"
    );
}

#[test]
fn active_set_needs_slh_dsa_key_only_from_slh_dsa_version() {
    let with_key = with_ed448_key(with_slh_dsa_key(validator(12), 12), 12);
    let without_key = validator(13);
    let validators: RegisteredValidatorMap = [
        (with_key.account, with_key.clone()),
        (without_key.account, without_key.clone()),
    ]
    .into_iter()
    .collect();
    let state = StakeTableState::new(
        validators,
        HashSet::new(),
        HashSet::new(),
        HashSet::new(),
        HashSet::new(),
        HashSet::new(),
    );

    assert_eq!(
        active_accounts(&state, SLH_DSA_VERSION),
        HashSet::from([with_key.account])
    );
    assert_eq!(
        active_accounts(&state, MAX_SUPPORTED_VERSION),
        HashSet::from([with_key.account, without_key.account])
    );
}

/// An authenticated validator with stake, a delegator, an x25519 key and a valid p2p address:
/// eligible at every version before `SLH_DSA_VERSION`. It has neither an SLH-DSA key nor an Ed448
/// key.
fn validator(seed: u8) -> RegisteredValidator<BLSPubKey> {
    let account = Address::repeat_byte(seed);
    let delegator = Address::repeat_byte(seed.wrapping_add(100));
    RegisteredValidator {
        account,
        stake_table_key: Some(BLSPubKey::generated_from_seed_indexed([seed; 32], 0).0),
        state_ver_key: Some(StateVerKey::generated_from_seed_indexed([seed; 32], 0).0),
        stake: U256::from(1000),
        commission: 500,
        delegators: [(delegator, U256::from(1000))].into_iter().collect(),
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
        slh_dsa_key: None,
        ed448_key: None,
    }
}

fn with_slh_dsa_key(v: RegisteredValidator<BLSPubKey>, seed: u8) -> RegisteredValidator<BLSPubKey> {
    RegisteredValidator {
        slh_dsa_key: Some(SlhDsaKeyBytes::from([seed; 32])),
        ..v
    }
}

/// The validator with an Ed448 key, which it needs beside the SLH-DSA key to be eligible from
/// `SLH_DSA_VERSION` on.
fn with_ed448_key(v: RegisteredValidator<BLSPubKey>, seed: u8) -> RegisteredValidator<BLSPubKey> {
    RegisteredValidator {
        ed448_key: Some(Ed448KeyBytes::from([seed; 57])),
        ..v
    }
}

fn authenticated(v: RegisteredValidator<BLSPubKey>) -> AuthenticatedValidator<BLSPubKey> {
    AuthenticatedValidator::try_from(v).unwrap()
}

fn active_accounts(state: &StakeTableState, protocol_version: Version) -> HashSet<Address> {
    ValidatorSet::from_state(state, protocol_version)
        .unwrap()
        .active_validators()
        .keys()
        .copied()
        .collect()
}

fn reference_rlp(file: &str) -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../data/insta_snapshots")
        .join(file);
    std::fs::read(&path).unwrap_or_else(|err| panic!("reading {path:?}: {err}"))
}

fn encode_rlp(v: &RegisteredValidator<BLSPubKey>) -> Vec<u8> {
    let mut bytes = vec![];
    v.encode(&mut bytes);
    bytes
}

fn decode_rlp(bytes: &[u8]) -> RegisteredValidator<BLSPubKey> {
    let mut buf = bytes;
    let v = RegisteredValidator::decode(&mut buf).unwrap();
    assert!(buf.is_empty(), "{} bytes left after decoding", buf.len());
    v
}
