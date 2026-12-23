//! Test validators whose keys have a BLS form and an SLH-DSA form, and stake
//! tables that name them by BLS key before an epoch and by SLH-DSA key from it
//! on.

use alloy::primitives::U256;
use hotshot_types::{
    PeerConfig, ValidatorConfig,
    consensus_pub_key::ConsensusPubKey,
    consensus_signature::ConsensusPrivKey,
    data::EpochNumber,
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

/// Test validator `index` of `seed`, whose private key holds a BLS secret and
/// an SLH-DSA secret.
///
/// The BLS secret is the one `generated_from_seed_indexed` gives for the same
/// seed and index, so the validator's BLS key is the key a [`TestTypes`] node
/// of that seed and index has. The SLH-DSA secret is derived from the same seed
/// and index. The config's `public_key` is the BLS form.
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
    );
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
        .expect("the validator's private key holds no SLH-DSA secret")
}

/// With a scheduled switch, quorum and DA members use their SLH-DSA keys from that epoch.
/// With no override, each decided root selects the quorum by its protocol version; the
/// configured DA committee keeps its genesis keys.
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
    switch_epoch: impl Into<Option<EpochNumber>>,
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
    let signing_quorum = peer_configs(quorum, SchemeId::SlhDsa);
    if let Some(epoch) = switch_epoch.into() {
        membership.add_quorum_committee(epoch, signing_quorum);
        membership.add_da_committee(epoch, peer_configs(da, SchemeId::SlhDsa));
    } else {
        membership.set_signing_quorum(signing_quorum);
    }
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
    let mut hasher = Shake256::default();
    hasher.update(b"hotshot-example-types SLH-DSA test key");
    hasher.update(&seed);
    hasher.update(&index.to_le_bytes());
    let mut key_seed = vec![0; ConsensusParameterSet::SEED_LEN];
    hasher.finalize_xof().read(&mut key_seed);
    SlhDsaPrivKey::from_seed(&key_seed).expect("a key seed of the parameter set's length")
}
