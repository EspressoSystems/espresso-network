//! Configured stake tables hold keys of one scheme.
//!
//! `GenesisStakeTables::new` rejects a stake table that mixes BLS and SLH-DSA keys, and a DA
//! committee that mixes them. The stake table and the DA committee may each have their own
//! scheme.

use alloy::primitives::U256;
use hotshot_example_types::{
    dual_key::{dual_key_validator, peer_config},
    node_types::TestTypesDualKey,
};
use hotshot_types::{
    PeerConfig, ValidatorConfig,
    traits::{election::GenesisStakeTables, signature_key::SchemeId},
};

type Validator = ValidatorConfig<TestTypesDualKey>;
type Peer = PeerConfig<TestTypesDualKey>;

/// The seed of the stake table validators.
const STAKE_SEED: [u8; 32] = [11; 32];
/// The seed of the DA committee validators.
const DA_SEED: [u8; 32] = [12; 32];

#[test]
fn stake_table_mixing_schemes_is_rejected() {
    let stake = validators(STAKE_SEED, 4);
    let mixed = vec![
        peer_config(&stake[0], SchemeId::Bls),
        peer_config(&stake[1], SchemeId::Bls),
        peer_config(&stake[2], SchemeId::SlhDsa),
        peer_config(&stake[3], SchemeId::SlhDsa),
    ];
    for da_scheme in [SchemeId::Bls, SchemeId::SlhDsa] {
        let da = peers(&validators(DA_SEED, 2), da_scheme);

        let result = GenesisStakeTables::new(mixed.clone(), da);
        assert!(
            result.is_err(),
            "{da_scheme:?} DA committee: a stake table that mixes schemes was accepted"
        );
    }
}

#[test]
fn da_committee_mixing_schemes_is_rejected() {
    let da = validators(DA_SEED, 4);
    let mixed = vec![
        peer_config(&da[0], SchemeId::SlhDsa),
        peer_config(&da[1], SchemeId::Bls),
        peer_config(&da[2], SchemeId::SlhDsa),
        peer_config(&da[3], SchemeId::Bls),
    ];
    for stake_scheme in [SchemeId::Bls, SchemeId::SlhDsa] {
        let stake = peers(&validators(STAKE_SEED, 4), stake_scheme);

        let result = GenesisStakeTables::new(stake, mixed.clone());
        assert!(
            result.is_err(),
            "{stake_scheme:?} stake table: a DA committee that mixes schemes was accepted"
        );
    }
}

#[test]
fn slh_dsa_stake_table_with_bls_da_committee_is_accepted() {
    let stake = peers(&validators(STAKE_SEED, 4), SchemeId::SlhDsa);
    let da = peers(&validators(DA_SEED, 2), SchemeId::Bls);

    let result = GenesisStakeTables::new(stake, da);
    assert!(result.is_ok(), "expected Ok, got {:?}", result.err());
}

#[test]
fn tables_of_one_scheme_are_accepted() {
    for scheme in [SchemeId::Bls, SchemeId::SlhDsa] {
        let stake = peers(&validators(STAKE_SEED, 4), scheme);
        let da = peers(&validators(DA_SEED, 2), scheme);

        let result = GenesisStakeTables::new(stake, da);
        assert!(
            result.is_ok(),
            "{scheme:?}: expected Ok, got {:?}",
            result.err()
        );
    }
}

/// `count` validators of `seed` with keys of both forms and distinct stakes.
fn validators(seed: [u8; 32], count: u64) -> Vec<Validator> {
    (0..count)
        .map(|index| dual_key_validator(seed, index, U256::from(100 + index), true))
        .collect()
}

fn peers(validators: &[Validator], scheme: SchemeId) -> Vec<Peer> {
    validators
        .iter()
        .map(|validator| peer_config(validator, scheme))
        .collect()
}
