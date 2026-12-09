//! `SignatureKey::scheme` reports the signature scheme a consensus key
//! verifies.
//!
//! BLS is the only scheme of consensus keys so far, so every `BLSPubKey`
//! reports `SchemeId::Bls`, however the key was made or read back.

use alloy_primitives::U256;
use hotshot_types::{
    consensus_signature::ConsensusPrivKey,
    signature_key::BLSPubKey,
    traits::signature_key::{SchemeId, SignatureKey},
};
use tagged_base64::TaggedBase64;

#[test]
fn keys_generated_from_a_seed_report_bls() {
    for (key, _) in seeded_key_pairs() {
        assert_eq!(key.scheme(), SchemeId::Bls, "key {key}");
    }
}

#[test]
fn keys_derived_from_a_private_key_report_bls() {
    let derived: Vec<_> = seeded_key_pairs()
        .into_iter()
        .map(|(key, private_key)| {
            let derived = BLSPubKey::from_private(&private_key);
            assert_eq!(derived, key, "the private key derives its own public key");
            derived
        })
        .collect();

    for key in derived {
        assert_eq!(key.scheme(), SchemeId::Bls, "key {key}");
    }
}

#[test]
fn genesis_proposer_key_reports_bls() {
    assert_eq!(BLSPubKey::genesis_proposer_pk().scheme(), SchemeId::Bls);
}

/// A key read back from a stake table entry, as the stake table of an epoch
/// holds it.
#[test]
fn keys_read_from_a_stake_table_entry_report_bls() {
    let read: Vec<_> = seeded_key_pairs()
        .into_iter()
        .map(|(key, _)| {
            let read = BLSPubKey::public_key(&key.stake_table_entry(U256::from(100)));
            assert_eq!(read, key, "the entry keeps the key");
            read
        })
        .collect();

    for key in read {
        assert_eq!(key.scheme(), SchemeId::Bls, "key {key}");
    }
}

/// A key decoded from each form it is written in: its own bytes, serde
/// (JSON and bincode), and tagged base64 (the value and its string).
#[test]
fn keys_after_a_round_trip_report_bls() {
    let decoded: Vec<_> = seeded_key_pairs()
        .into_iter()
        .flat_map(|(key, _)| round_trips(&key))
        .collect();

    for (form, key) in decoded {
        assert_eq!(key.scheme(), SchemeId::Bls, "{form}: key {key}");
    }
}

/// `key` decoded from each form it is written in, named by the form.
fn round_trips(key: &BLSPubKey) -> Vec<(&'static str, BLSPubKey)> {
    let bytes = <BLSPubKey as SignatureKey>::from_bytes(&SignatureKey::to_bytes(key))
        .expect("the key decodes from its bytes");
    let json = serde_json::from_str(&serde_json::to_string(key).expect("the key encodes"))
        .expect("the key decodes from JSON");
    let bincode = bincode::deserialize(&bincode::serialize(key).expect("the key encodes"))
        .expect("the key decodes from bincode");
    let tagged: TaggedBase64 = (*key).into();
    let tagged_base64 = BLSPubKey::try_from(&tagged).expect("the key decodes from tagged base64");
    let parsed = TaggedBase64::parse(&key.to_string()).expect("the key string parses");
    let string = BLSPubKey::try_from(&parsed).expect("the key decodes from its string");

    let decoded = vec![
        ("bytes", bytes),
        ("json", json),
        ("bincode", bincode),
        ("tagged base64", tagged_base64),
        ("string", string),
    ];
    for (form, decoded) in &decoded {
        assert_eq!(decoded, key, "{form}: the round trip keeps the key");
    }
    decoded
}

/// Key pairs from several seeds, and several indices of each seed.
fn seeded_key_pairs() -> Vec<(BLSPubKey, ConsensusPrivKey)> {
    [[0u8; 32], [1; 32], [42; 32], [255; 32]]
        .into_iter()
        .flat_map(|seed| {
            [0, 1, 9, u64::MAX]
                .into_iter()
                .map(move |index| BLSPubKey::generated_from_seed_indexed(seed, index))
        })
        .collect()
}
