//! How the v2 responses name a validator.
//!
//! A validator signs with a BLS key until the network switches to SLH-DSA, so a client that
//! follows one across the switch reads the consensus key of either scheme, and joins on the L1
//! account, which the switch does not change. The BLS-typed fields that named the key before are
//! deprecated: they keep their value in a BLS epoch and are absent for an SLH-DSA key.

use std::collections::HashMap;

use alloy::primitives::{Address, U256};
use espresso_api::{proto, v1::node::StakeTableWithEpochNumber};
use espresso_types::{PubKey, SeqTypes};
use hotshot_types::{
    PeerConfig, data::EpochNumber, signature_key::BLSPubKey, slh_dsa::SlhDsaPubKey,
    traits::signature_key::SignatureKey,
};
use serde_json::json;

#[test]
fn stake_table_names_the_account_of_each_validator_that_has_one() {
    let (bls, configured, slh_dsa) = (bls_key(0), bls_key(1), slh_dsa_key(7));
    let accounts = HashMap::from([
        (bls, Address::repeat_byte(0xab)),
        (slh_dsa, Address::repeat_byte(0xcd)),
    ]);
    let table = StakeTableWithEpochNumber {
        epoch: Some(EpochNumber::new(3)),
        stake_table: vec![peer(bls), peer(configured), peer(slh_dsa)],
    };

    let response = proto::StakeTableResponse::from((table, &accounts));

    assert_eq!(response.epoch, Some(3));
    let keys: Vec<_> = response.stake_table.iter().map(consensus_key).collect();
    assert_eq!(keys, [bls, configured, slh_dsa].map(|key| key.to_string()));
    let accounts: Vec<_> = response
        .stake_table
        .iter()
        .map(|peer| peer.account.as_deref())
        .collect();
    assert_eq!(
        accounts,
        [
            Some("0xabababababababababababababababababababab"),
            None,
            Some("0xcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd"),
        ]
    );
}

#[test]
fn account_is_a_new_json_field_of_a_peer_and_absent_without_one() {
    let table = |accounts: &HashMap<PubKey, Address>| {
        let table = StakeTableWithEpochNumber {
            epoch: None,
            stake_table: vec![peer(bls_key(0))],
        };
        serde_json::to_value(proto::StakeTableResponse::from((table, accounts))).unwrap()
    };

    let named = table(&HashMap::from([(bls_key(0), Address::repeat_byte(0xab))]));
    let unnamed = table(&HashMap::new());

    assert_eq!(
        named["stakeTable"][0]["account"],
        json!("0xabababababababababababababababababababab")
    );
    assert_eq!(unnamed["stakeTable"][0].get("account"), None);
}

// A peer of the node's configuration is not rendered from an L1 stake table.
#[test]
fn configured_peer_has_no_account() {
    assert_eq!(proto::PeerConfig::from(peer(bls_key(0))).account, None);
}

#[test]
fn participation_names_the_account_of_each_validator_that_has_one() {
    let (bls, unnamed, slh_dsa) = (bls_key(0), bls_key(1), slh_dsa_key(7));
    let fractions = HashMap::from([(bls, 0.25), (unnamed, 0.5), (slh_dsa, 1.0)]);
    let accounts = HashMap::from([
        (bls, Address::repeat_byte(0xab)),
        (slh_dsa, Address::repeat_byte(0xcd)),
    ]);

    let response = proto::ParticipationResponse::from((fractions, &accounts));

    let account_of: HashMap<_, _> = response
        .participation
        .iter()
        .map(|entry| {
            let key = entry.consensus_key.as_ref().unwrap().key.clone();
            (key, entry.account.as_deref())
        })
        .collect();
    assert_eq!(
        account_of,
        HashMap::from([
            (
                bls.to_string(),
                Some("0xabababababababababababababababababababab")
            ),
            (unnamed.to_string(), None),
            (
                slh_dsa.to_string(),
                Some("0xcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd")
            ),
        ])
    );
}

#[test]
fn account_is_a_new_json_field_of_a_participation_entry() {
    let response = proto::ParticipationResponse::from((
        HashMap::from([(bls_key(0), 0.5)]),
        &HashMap::from([(bls_key(0), Address::repeat_byte(0xab))]),
    ));

    let json = serde_json::to_value(response).unwrap();

    assert_eq!(
        json["participation"][0]["account"],
        json!("0xabababababababababababababababababababab")
    );
}

#[test]
#[expect(deprecated, reason = "checks what the deprecated field holds")]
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
#[expect(deprecated, reason = "checks what the deprecated field holds")]
fn participation_entries_name_the_consensus_key_in_both_fields() {
    let keys = [bls_key(0), bls_key(1), bls_key(2)];
    let fractions: HashMap<PubKey, f64> = keys.into_iter().zip([0.25, 0.5, 1.0]).collect();

    let response = proto::ParticipationResponse::from((fractions.clone(), &HashMap::new()));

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
    let participation = serde_json::to_value(proto::ParticipationResponse::from((
        HashMap::from([(bls_key(0), 0.5)]),
        &HashMap::new(),
    )))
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

// A BLS-typed field cannot hold an SLH-DSA key, so a client still reading it finds none rather
// than a key of the wrong type.
#[test]
fn an_slh_dsa_key_is_only_a_consensus_key_in_json() {
    let key = slh_dsa_key(7).to_string();

    let entry = serde_json::to_value(stake_table_entry(slh_dsa_key(7))).unwrap();
    let participation = serde_json::to_value(proto::ParticipationResponse::from((
        HashMap::from([(slh_dsa_key(7), 0.5)]),
        &HashMap::new(),
    )))
    .unwrap();

    assert_eq!(
        entry,
        json!({"stakeAmount": "0x7", "consensusKey": {"key": key}})
    );
    assert_eq!(
        participation,
        json!({"participation": [{"participation": 0.5, "consensusKey": {"key": key}}]})
    );
}

#[test]
fn bls_epoch_responses_keep_their_bytes() {
    let accounts = HashMap::from([(bls_key(0), Address::repeat_byte(0xab))]);
    let table = proto::StakeTableResponse::from((
        StakeTableWithEpochNumber {
            epoch: Some(EpochNumber::new(3)),
            stake_table: vec![peer(bls_key(0))],
        },
        &accounts,
    ));
    let participation = proto::ParticipationResponse::from((
        HashMap::from([(bls_key(0), 0.25), (bls_key(1), 0.5)]),
        &accounts,
    ));

    assert_eq!(
        serde_json::to_string_pretty(&table).unwrap(),
        BLS_STAKE_TABLE
    );
    assert_eq!(
        serde_json::to_string_pretty(&participation).unwrap(),
        BLS_PARTICIPATION
    );
}

// What the API served for a BLS epoch before the BLS-typed fields were deprecated, pretty-printed:
// the same tokens in the same order as the compact form.
const BLS_STAKE_TABLE: &str = r#"{
  "epoch": "3",
  "stakeTable": [
    {
      "stakeTableEntry": {
        "stakeKey": {
          "key": "BLS_VER_KEY~YUMp62sfuHY4h7Uc3NuiD-iKa5aaJ7XfaoeXFWi4rgUsly6Si9UTSa3GRQfUkEPL0yRu7M3mjMwL9gWKss6VLZBif-5I6gmhfAWiFBkBSn2k4YK8yRYLILBPG0yVZWcgeI-54-yVvFKjR1doeOCIatgPf_ietXK1HzuuKbYvla-U"
        },
        "stakeAmount": "0x7",
        "consensusKey": {
          "key": "BLS_VER_KEY~YUMp62sfuHY4h7Uc3NuiD-iKa5aaJ7XfaoeXFWi4rgUsly6Si9UTSa3GRQfUkEPL0yRu7M3mjMwL9gWKss6VLZBif-5I6gmhfAWiFBkBSn2k4YK8yRYLILBPG0yVZWcgeI-54-yVvFKjR1doeOCIatgPf_ietXK1HzuuKbYvla-U"
        }
      },
      "stateVerKey": {
        "key": "SCHNORR_VER_KEY~lJqDaVZyM0hWP2Br52IX5FeE-dCAIC-dPX7bL5-qUx-vjbunwe-ENOeZxj6FuOyvDCFzoGeP7yZ0fM995qF-CRE"
      },
      "account": "0xabababababababababababababababababababab"
    }
  ]
}"#;

const BLS_PARTICIPATION: &str = r#"{
  "participation": [
    {
      "key": {
        "key": "BLS_VER_KEY~0m2cPGxajrm6AWkTbBQ6lZ76-I59dVzRxcFOmLxwJCFkNeLIrk7DkLcMKxLGljS1rajJDskWw1kmBC5vFTKjG2VhNVsRjwZlQew7v-WYrq0tOZTmA08_R7AbqK7BIpsL1r1f4fCVG81WiCICAQ0gcEdxZ3nzdCGb535bMGR6PxCK"
      },
      "participation": 0.5,
      "consensusKey": {
        "key": "BLS_VER_KEY~0m2cPGxajrm6AWkTbBQ6lZ76-I59dVzRxcFOmLxwJCFkNeLIrk7DkLcMKxLGljS1rajJDskWw1kmBC5vFTKjG2VhNVsRjwZlQew7v-WYrq0tOZTmA08_R7AbqK7BIpsL1r1f4fCVG81WiCICAQ0gcEdxZ3nzdCGb535bMGR6PxCK"
      }
    },
    {
      "key": {
        "key": "BLS_VER_KEY~YUMp62sfuHY4h7Uc3NuiD-iKa5aaJ7XfaoeXFWi4rgUsly6Si9UTSa3GRQfUkEPL0yRu7M3mjMwL9gWKss6VLZBif-5I6gmhfAWiFBkBSn2k4YK8yRYLILBPG0yVZWcgeI-54-yVvFKjR1doeOCIatgPf_ietXK1HzuuKbYvla-U"
      },
      "participation": 0.25,
      "consensusKey": {
        "key": "BLS_VER_KEY~YUMp62sfuHY4h7Uc3NuiD-iKa5aaJ7XfaoeXFWi4rgUsly6Si9UTSa3GRQfUkEPL0yRu7M3mjMwL9gWKss6VLZBif-5I6gmhfAWiFBkBSn2k4YK8yRYLILBPG0yVZWcgeI-54-yVvFKjR1doeOCIatgPf_ietXK1HzuuKbYvla-U"
      },
      "account": "0xabababababababababababababababababababab"
    }
  ]
}"#;

fn stake_table_entry(key: PubKey) -> proto::StakeTableEntry {
    proto::PeerConfig::from(peer(key))
        .stake_table_entry
        .unwrap()
}

fn consensus_key(peer: &proto::PeerConfig) -> &str {
    let entry = peer.stake_table_entry.as_ref().unwrap();
    &entry.consensus_key.as_ref().unwrap().key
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
