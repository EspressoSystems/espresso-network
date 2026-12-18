//! Test validators whose keys have a BLS form and a post-quantum form (an
//! SLH-DSA and an Ed448 key), and stake tables that name them by BLS key before
//! an epoch and by their post-quantum key from it on.

use alloy::primitives::U256;
use hotshot_types::{
    PeerConfig, ValidatorConfig,
    consensus_pub_key::ConsensusPubKey,
    consensus_signature::ConsensusPrivKey,
    data::EpochNumber,
    ed448::Ed448PrivKey,
    slh_dsa::{ConsensusParameterSet, ParameterSet, SlhDsaPrivKey},
    traits::{
        election::Membership,
        node_implementation::NodeType,
        signature_key::{SchemeId, SignatureKey},
    },
};
use sha3::{
    Shake256,
    digest::{ExtendableOutput, Update, XofReader},
};

use crate::{membership::TestableMembership, node_types::TestTypesDualKey};

/// The membership of [`TestTypesDualKey`].
pub type DualKeyMembership = <TestTypesDualKey as NodeType>::Membership;

/// Test validator `index` of `seed`, whose private key holds a BLS secret, an
/// SLH-DSA secret and an Ed448 secret.
///
/// The BLS secret is the one `generated_from_seed_indexed` gives for the same
/// seed and index, so the validator's BLS key is the key a [`TestTypes`] node
/// of that seed and index has. The SLH-DSA and Ed448 secrets are derived from
/// the same seed and index. The config's `public_key` is the BLS form.
///
/// [`TestTypes`]: crate::node_types::TestTypes
pub fn dual_key_validator(
    seed: [u8; 32],
    index: u64,
    stake_value: U256,
    is_da: bool,
) -> ValidatorConfig<TestTypesDualKey> {
    let config = ValidatorConfig::<TestTypesDualKey>::generated_from_seed_indexed(
        seed,
        index,
        stake_value,
        is_da,
    );
    let private_key = ConsensusPrivKey::new(
        config.private_key.bls().clone(),
        Some(slh_dsa_secret(seed, index)),
    )
    .with_ed448(Some(ed448_secret(seed, index)));
    ValidatorConfig {
        private_key,
        ..config
    }
}

/// The peer config of `validator` named by its key of `scheme`.
///
/// # Panics
/// If the validator's private key holds no secret of `scheme`.
pub fn peer_config(
    validator: &ValidatorConfig<TestTypesDualKey>,
    scheme: SchemeId,
) -> PeerConfig<TestTypesDualKey> {
    PeerConfig {
        stake_table_entry: key_of(validator, scheme).stake_table_entry(validator.stake_value),
        ..validator.public_config()
    }
}

/// The key of `scheme` of `validator`.
///
/// # Panics
/// If the validator's private key holds no secret of `scheme`.
fn key_of(validator: &ValidatorConfig<TestTypesDualKey>, scheme: SchemeId) -> ConsensusPubKey {
    // Every private key gives a BLS key, so only the SLH-DSA form can be missing.
    ConsensusPubKey::from_private_for(&validator.private_key, scheme)
        .expect("the validator's private key holds no SLH-DSA secret, or no Ed448 secret")
}

/// A membership of `quorum` and `da` that names them by their BLS keys before
/// `switch_epoch` and by their SLH-DSA keys from it on.
///
/// Each quorum validator's SLH-DSA key is registered for its BLS key, as its
/// record on L1 would hold it.
///
/// The views before the first epoch run on the BLS keys. As with
/// `StrictMembership::new`, only `first_epoch` and the epoch after it hold
/// stake tables at the start.
///
/// # Panics
/// If `quorum` is empty, or a validator's private key holds no SLH-DSA secret.
pub fn switching_membership(
    quorum: &[ValidatorConfig<TestTypesDualKey>],
    da: &[ValidatorConfig<TestTypesDualKey>],
    epoch_height: u64,
    first_epoch: EpochNumber,
    switch_epoch: EpochNumber,
) -> DualKeyMembership {
    let membership = DualKeyMembership::new(
        peer_configs(quorum, SchemeId::Bls),
        peer_configs(da, SchemeId::Bls),
        quorum[0].public_key,
        epoch_height,
        first_epoch,
    );
    for validator in quorum {
        membership.register_slh_dsa_key(
            key_of(validator, SchemeId::Bls),
            key_of(validator, SchemeId::SlhDsa),
        );
    }
    membership.add_quorum_committee(switch_epoch, peer_configs(quorum, SchemeId::SlhDsa));
    membership.add_da_committee(switch_epoch, peer_configs(da, SchemeId::SlhDsa));
    membership
}

fn peer_configs(
    validators: &[ValidatorConfig<TestTypesDualKey>],
    scheme: SchemeId,
) -> Vec<PeerConfig<TestTypesDualKey>> {
    validators
        .iter()
        .map(|validator| peer_config(validator, scheme))
        .collect()
}

/// The SLH-DSA secret of test validator `index` of `seed`: the key of a key
/// seed that SHAKE256 derives from both.
fn slh_dsa_secret(seed: [u8; 32], index: u64) -> SlhDsaPrivKey {
    let mut key_seed = vec![0; ConsensusParameterSet::SEED_LEN];
    derive(
        b"hotshot-example-types SLH-DSA test key",
        seed,
        index,
        &mut key_seed,
    );
    SlhDsaPrivKey::from_seed(&key_seed).expect("a key seed of the parameter set's length")
}

/// The Ed448 secret of test validator `index` of `seed`: 57 bytes that
/// SHAKE256 derives from both, under another label than the SLH-DSA secret's.
fn ed448_secret(seed: [u8; 32], index: u64) -> Ed448PrivKey {
    let mut secret = [0; Ed448PrivKey::LEN];
    derive(
        b"hotshot-example-types Ed448 test key",
        seed,
        index,
        &mut secret,
    );
    Ed448PrivKey::try_from(secret.as_slice()).expect("57 bytes are an Ed448 secret")
}

/// Fills `out` with SHAKE256 of `label`, `seed` and `index`.
fn derive(label: &[u8], seed: [u8; 32], index: u64, out: &mut [u8]) {
    let mut hasher = Shake256::default();
    hasher.update(label);
    hasher.update(&seed);
    hasher.update(&index.to_le_bytes());
    hasher.finalize_xof().read(out);
}
