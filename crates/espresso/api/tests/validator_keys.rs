//! How the v2 responses name a validator.
//!
//! A validator signs with a BLS key until the network switches to SLH-DSA, so a client that
//! follows one across the switch reads the consensus key of either scheme. The fields that carry
//! a BLS key today keep their value.

use std::collections::HashMap;

use alloy::primitives::U256;
use espresso_api::proto;
use espresso_types::{PubKey, SeqTypes};
use hotshot_types::{
    PeerConfig, signature_key::BLSPubKey, slh_dsa::SlhDsaPubKey,
    traits::signature_key::SignatureKey,
};
use serde_json::json;

#[test]
fn stake_table_entry_names_a_bls_key_in_both_fields() {
    let key = bls_key(0);

    let entry = stake_table_entry(key);

    assert!(key.to_string().starts_with("BLS_VER_KEY~"), "{key}");
    assert_eq!(entry.stake_key.unwrap().key, key.to_string());
    assert_eq!(entry.consensus_key.unwrap().key, key.to_string());
}

#[test]
fn stake_table_entry_names_an_slh_dsa_key_as_the_consensus_key() {
    let key = slh_dsa_key(7);

    let entry = stake_table_entry(key);

    let consensus_key = entry.consensus_key.unwrap().key;
    assert_eq!(consensus_key, key.to_string());
    assert!(
        consensus_key.starts_with(&format!("{}~", SlhDsaPubKey::TAG)),
        "{consensus_key}"
    );
}

#[test]
fn participation_entries_name_the_consensus_key_in_both_fields() {
    let keys = [bls_key(0), bls_key(1), bls_key(2)];
    let fractions: HashMap<PubKey, f64> = keys.into_iter().zip([0.25, 0.5, 1.0]).collect();

    let response = proto::ParticipationResponse::from(fractions.clone());

    assert_eq!(response.participation.len(), keys.len());
    for entry in &response.participation {
        let key = &entry.key.as_ref().unwrap().key;
        assert_eq!(&entry.consensus_key.as_ref().unwrap().key, key);
        assert_eq!(
            entry.participation,
            fractions[&key.parse::<PubKey>().unwrap()]
        );
    }
    let order: Vec<_> = response
        .participation
        .iter()
        .map(|entry| &entry.key.as_ref().unwrap().key)
        .collect();
    assert!(order.is_sorted(), "{order:?}");
}

#[test]
fn consensus_key_is_a_new_json_field_beside_the_bls_typed_one() {
    let key = bls_key(0).to_string();

    let entry = serde_json::to_value(stake_table_entry(bls_key(0))).unwrap();
    let participation =
        serde_json::to_value(proto::ParticipationResponse::from(HashMap::from([(
            bls_key(0),
            0.5,
        )])))
        .unwrap();

    assert_eq!(
        entry,
        json!({
            "stakeKey": {"key": key},
            "stakeAmount": "0x7",
            "consensusKey": {"key": key},
        })
    );
    assert_eq!(
        participation,
        json!({"participation": [{
            "key": {"key": key},
            "participation": 0.5,
            "consensusKey": {"key": key},
        }]})
    );
}

fn stake_table_entry(key: PubKey) -> proto::StakeTableEntry {
    proto::PeerConfig::from(peer(key))
        .stake_table_entry
        .unwrap()
}

fn peer(key: PubKey) -> PeerConfig<SeqTypes> {
    PeerConfig {
        stake_table_entry: key.stake_table_entry(U256::from(7)),
        ..PeerConfig::test_default()
    }
}

fn bls_key(index: u64) -> PubKey {
    BLSPubKey::generated_from_seed_indexed([1; 32], index)
        .0
        .into()
}

fn slh_dsa_key(byte: u8) -> PubKey {
    SlhDsaPubKey::try_from(&[byte; 32][..]).unwrap().into()
}
