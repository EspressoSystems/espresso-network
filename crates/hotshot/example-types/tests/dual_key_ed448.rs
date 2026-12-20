//! The Ed448 secret of a test validator with dual keys: `dual_key_validator` also loads an Ed448
//! secret, derived from the seed and the index, so the validator's key of the SLH-DSA scheme is
//! the hybrid pair of its SLH-DSA key and that secret's Ed448 key, and it signs in that form.

use std::collections::BTreeSet;

use alloy::primitives::U256;
use hotshot_example_types::{
    dual_key::{dual_key_validator, peer_config},
    node_types::TestTypesDualKey,
};
use hotshot_types::{
    ValidatorConfig,
    consensus_pub_key::ConsensusPubKey,
    ed448::Ed448PubKey,
    hybrid::HybridPubKey,
    slh_dsa::SlhDsaPubKey,
    traits::signature_key::{SchemeId, SignatureKey},
};

type Validator = ValidatorConfig<TestTypesDualKey>;

/// The seed of the validators.
const SEED: [u8; 32] = [7; 32];
const DATA: &[u8] = b"a consensus message";

#[test]
fn dual_key_validator_holds_an_ed448_secret() {
    for index in 0..4 {
        let validator = dual_key_validator(SEED, index, U256::from(100), false);
        assert!(validator.private_key.ed448().is_some(), "index {index}");
    }
}

#[test]
fn ed448_secret_is_the_same_for_the_same_seed_and_index() {
    let first = ed448_key(&dual_key_validator(SEED, 2, U256::from(500), true));
    let second = ed448_key(&dual_key_validator(SEED, 2, U256::from(500), true));

    assert_eq!(first, second);
}

#[test]
fn ed448_keys_differ_between_indices_and_seeds() {
    let by_index: BTreeSet<_> = (0..4)
        .map(|index| ed448_key(&dual_key_validator(SEED, index, U256::ONE, false)))
        .collect();
    assert_eq!(by_index.len(), 4, "keys of indices 0 to 3 of one seed");

    for index in [0, 1] {
        let first = ed448_key(&dual_key_validator([7; 32], index, U256::ONE, false));
        let second = ed448_key(&dual_key_validator([8; 32], index, U256::ONE, false));
        assert_ne!(first, second, "keys of index {index} of two seeds");
    }
}

#[test]
fn key_of_slh_dsa_scheme_is_the_pair_of_the_slh_dsa_key_and_the_ed448_key() {
    for index in 0..4 {
        let validator = dual_key_validator(SEED, index, U256::ONE, false);
        let pair = HybridPubKey::new(slh_dsa_key(&validator), ed448_key(&validator));

        assert_eq!(
            ConsensusPubKey::from_private_for(&validator.private_key, SchemeId::Hybrid),
            Some(ConsensusPubKey::Hybrid(pair)),
            "index {index}"
        );
    }
}

#[test]
fn slh_dsa_peer_config_names_the_validator_by_its_pair() {
    let validator = dual_key_validator(SEED, 1, U256::from(300), true);
    let pair = HybridPubKey::new(slh_dsa_key(&validator), ed448_key(&validator));

    let entry = peer_config(&validator, SchemeId::Hybrid).stake_table_entry;
    assert_eq!(entry.stake_key, ConsensusPubKey::Hybrid(pair));
    assert_eq!(entry.stake_amount, U256::from(300));
}

/// A node of [`TestTypesDualKey`] signs in an SLH-DSA epoch with its private key, and its peers
/// check the signature under the key of its peer config.
#[test]
fn slh_dsa_signature_of_the_validator_validates_under_its_peer_key() {
    let validator = dual_key_validator(SEED, 0, U256::ONE, false);

    let signature = ConsensusPubKey::sign(&validator.private_key, DATA, SchemeId::Hybrid).unwrap();
    let key = peer_config(&validator, SchemeId::Hybrid)
        .stake_table_entry
        .stake_key;
    assert!(key.validate(&signature, DATA));
}

fn slh_dsa_key(validator: &Validator) -> SlhDsaPubKey {
    validator
        .private_key
        .slh_dsa()
        .expect("the validator's private key holds no SLH-DSA secret")
        .public_key()
}

fn ed448_key(validator: &Validator) -> Ed448PubKey {
    validator
        .private_key
        .ed448()
        .expect("the validator's private key holds no Ed448 secret")
        .public_key()
}
