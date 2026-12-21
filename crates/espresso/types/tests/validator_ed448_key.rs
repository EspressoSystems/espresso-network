//! The Ed448 key of a registered validator: its encodings (RLP, JSON, bincode), its commitment,
//! and the stake table hash.
//!
//! Validators stored or hashed before the key existed must keep their bytes and hashes, so the
//! tests also check the RLP without a key against today's.

use std::collections::HashSet;

use alloy::primitives::{Address, U256};
use alloy_rlp::{Decodable, Encodable};
use committable::Committable;
use espresso_types::{StakeTableState, v0_3::RegisteredValidator};
use hotshot_contract_adapter::stake_table::{Ed448KeyBytes, SlhDsaKeyBytes};
use hotshot_types::{
    addr::NetAddr,
    light_client::StateVerKey,
    signature_key::BLSPubKey,
    traits::signature_key::{SignatureKey, StateSignatureKey},
    x25519,
};

/// RLP of `RegisteredValidator`s from before the key existed, as the reference tests pin them.
const REFERENCE_RLP: [&str; 3] = [
    "espresso_types__reference_tests__registered_validator.snap.bin",
    "espresso_types__reference_tests__registered_validator_empty.snap.bin",
    "espresso_types__reference_tests__registered_validator_slh_dsa.snap.bin",
];

#[test]
fn commitment_includes_ed448_key() {
    for authenticated in [true, false] {
        for base in [validator(1), with_slh_dsa_key(validator(1), 1)] {
            let without_key = RegisteredValidator {
                authenticated,
                ..base
            };
            let with_key = with_ed448_key(without_key.clone(), 1);
            let with_other_key = with_ed448_key(without_key.clone(), 2);

            let commitments = [
                without_key.commit(),
                with_key.commit(),
                with_other_key.commit(),
            ];
            let case = format!(
                "authenticated: {authenticated}, SLH-DSA key: {}",
                without_key.slh_dsa_key.is_some()
            );
            assert_ne!(commitments[0], commitments[1], "{case}");
            assert_ne!(commitments[0], commitments[2], "{case}");
            assert_ne!(commitments[1], commitments[2], "{case}");
        }
    }
}

#[test]
fn stake_table_hash_includes_ed448_key() {
    let without_key = validator(2);
    let with_key = with_ed448_key(without_key.clone(), 2);
    assert_ne!(stake_table_hash(&without_key), stake_table_hash(&with_key));
}

#[test]
fn rlp_without_ed448_key_keeps_reference_bytes() {
    for file in REFERENCE_RLP {
        let bytes = reference_rlp(file);
        let decoded = decode_rlp(&bytes);
        assert_eq!(decoded.ed448_key, None, "{file}");
        assert_eq!(encode_rlp(&decoded), bytes, "{file}");

        let with_key = with_ed448_key(decoded, 3);
        assert_ne!(encode_rlp(&with_key), bytes, "{file}");
    }
}

#[test]
fn rlp_round_trips_ed448_key_with_slh_dsa_key() {
    let v = with_ed448_key(with_slh_dsa_key(validator(4), 4), 4);
    assert_rlp_round_trips(&v);
}

#[test]
fn rlp_round_trips_ed448_key_without_slh_dsa_key() {
    // The SLH-DSA key, before the Ed448 key, is not set.
    let v = with_ed448_key(validator(5), 5);
    assert_eq!(v.slh_dsa_key, None);
    assert_rlp_round_trips(&v);
}

#[test]
fn rlp_round_trips_ed448_key_without_other_optional_fields() {
    let only_key = RegisteredValidator {
        stake_table_key: None,
        state_ver_key: None,
        authenticated: false,
        x25519_key: None,
        p2p_addr: None,
        slh_dsa_key: None,
        ..validator(6)
    };
    assert_rlp_round_trips(&with_ed448_key(only_key, 6));
}

#[test]
fn rlp_stores_the_raw_ed448_key() {
    // The key is the last RLP field: an RLP string of the 57 bytes L1 stores, with no other
    // framing. A string of 56 bytes or more has a long header: 0xb7 + 1 length byte, then 57.
    let key = ed448_key_bytes(7);
    let mut expected = vec![0xb8, 57];
    expected.extend_from_slice(&key);
    for base in [validator(7), with_slh_dsa_key(validator(7), 7)] {
        let bytes = encode_rlp(&with_ed448_key(base.clone(), 7));
        assert!(
            bytes.ends_with(&expected),
            "SLH-DSA key: {}, {bytes:02x?}",
            base.slh_dsa_key.is_some()
        );
    }
}

#[test]
fn rlp_decodes_only_a_57_byte_ed448_key() {
    // A validator's RLP, with an SLH-DSA key as its last field, and a string appended after it
    // as the Ed448 key.
    let base = with_slh_dsa_key(validator(8), 8);

    let bytes = rlp_with_appended_string(&encode_rlp(&base), &ed448_key_bytes(8));
    let decoded = RegisteredValidator::<BLSPubKey>::decode(&mut bytes.as_slice())
        .expect("a 57-byte Ed448 key must decode");
    assert_eq!(decoded, with_ed448_key(base.clone(), 8));

    for len in [56, 58] {
        let bytes = rlp_with_appended_string(&encode_rlp(&base), &vec![8; len]);
        assert!(
            RegisteredValidator::<BLSPubKey>::decode(&mut bytes.as_slice()).is_err(),
            "an Ed448 key of {len} bytes must not decode"
        );
    }
}

#[test]
fn json_keeps_ed448_key_and_reads_json_without_it() {
    // JSON stored or served before the key existed has no `ed448_key` member.
    let without_key = with_slh_dsa_key(validator(9), 9);
    let mut old_json = serde_json::to_value(&without_key).unwrap();
    old_json.as_object_mut().unwrap().remove("ed448_key");
    let decoded: RegisteredValidator<BLSPubKey> = serde_json::from_value(old_json).unwrap();
    assert_eq!(decoded, without_key);

    let with_key = with_ed448_key(without_key, 9);
    let json = serde_json::to_string(&with_key).unwrap();
    let decoded: RegisteredValidator<BLSPubKey> = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, with_key);
}

#[test]
fn json_writes_ed448_key_as_0x_hex_or_null() {
    let with_key = with_ed448_key(validator(10), 10);
    let json = serde_json::to_value(&with_key).unwrap();
    assert_eq!(
        json["ed448_key"],
        serde_json::Value::String(format!("0x{}", lowercase_hex(&ed448_key_bytes(10))))
    );

    let json = serde_json::to_value(validator(10)).unwrap();
    assert_eq!(json.get("ed448_key"), Some(&serde_json::Value::Null));
}

#[test]
fn bincode_round_trips_ed448_key() {
    let with_key = with_ed448_key(with_slh_dsa_key(validator(11), 11), 11);
    let bytes = bincode::serialize(&with_key).unwrap();
    let decoded: RegisteredValidator<BLSPubKey> = bincode::deserialize(&bytes).unwrap();
    assert_eq!(decoded, with_key);
}

/// An authenticated validator with stake, a delegator, an x25519 key and a p2p address. It has
/// neither an SLH-DSA key nor an Ed448 key.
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

fn with_ed448_key(v: RegisteredValidator<BLSPubKey>, seed: u8) -> RegisteredValidator<BLSPubKey> {
    RegisteredValidator {
        ed448_key: Some(Ed448KeyBytes::from(ed448_key_bytes(seed))),
        ..v
    }
}

/// 57 distinct bytes, with values above 0x9f so that their hex form has the digits `a` to `f`.
fn ed448_key_bytes(seed: u8) -> [u8; 57] {
    std::array::from_fn(|i| seed.wrapping_add((i as u8).wrapping_mul(37)))
}

fn lowercase_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn stake_table_hash(
    v: &RegisteredValidator<BLSPubKey>,
) -> committable::Commitment<StakeTableState> {
    StakeTableState::new(
        [(v.account, v.clone())].into_iter().collect(),
        HashSet::new(),
        HashSet::new(),
        HashSet::new(),
        HashSet::new(),
        HashSet::new(),
    )
    .commit()
}

fn assert_rlp_round_trips(v: &RegisteredValidator<BLSPubKey>) {
    let bytes = encode_rlp(v);
    assert_eq!(bytes.len(), v.length());
    assert_eq!(decode_rlp(&bytes), *v);
}

/// `rlp`, the RLP list of a validator, with `field` appended to the list as one more RLP string.
fn rlp_with_appended_string(rlp: &[u8], field: &[u8]) -> Vec<u8> {
    let mut buf = rlp;
    let header = alloy_rlp::Header::decode(&mut buf).unwrap();
    assert!(header.list);
    let mut payload = buf[..header.payload_length].to_vec();
    field.encode(&mut payload);
    let mut bytes = vec![];
    alloy_rlp::Header {
        list: true,
        payload_length: payload.len(),
    }
    .encode(&mut bytes);
    bytes.extend_from_slice(&payload);
    bytes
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
