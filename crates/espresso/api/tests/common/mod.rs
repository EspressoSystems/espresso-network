//! The keys and peers the tests of this crate render.

// Each test binary compiles its own copy of this module and uses some of it.
#![allow(dead_code)]

use alloy::primitives::U256;
use espresso_types::{PubKey, SeqTypes};
use hotshot_types::{
    PeerConfig, ed448::Ed448PubKey, hybrid::HybridPubKey, signature_key::BLSPubKey,
    slh_dsa::SlhDsaPubKey, traits::signature_key::SignatureKey,
};

/// A peer that stakes 7 under `key` and has published no network address.
pub fn peer(key: PubKey) -> PeerConfig<SeqTypes> {
    PeerConfig {
        stake_table_entry: key.stake_table_entry(U256::from(7)),
        ..PeerConfig::test_default()
    }
}

pub fn bls_key(index: u64) -> PubKey {
    BLSPubKey::generated_from_seed_indexed([1; 32], index)
        .0
        .into()
}

/// A post-quantum consensus key: an SLH-DSA key and an Ed448 key, both of bytes `byte`.
pub fn slh_dsa_key(byte: u8) -> PubKey {
    HybridPubKey::new(
        SlhDsaPubKey::try_from(&[byte; 32][..]).unwrap(),
        Ed448PubKey::try_from(&[byte; Ed448PubKey::LEN][..]).unwrap(),
    )
    .into()
}
