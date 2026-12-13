//! The first SLH-DSA epoch that a membership knows, and the scheme a signer uses for an epoch
//! whose stake table is not in memory.
//!
//! The switch from BLS to SLH-DSA keys has no way back: the stake tables of a chain are BLS below
//! some epoch and SLH-DSA from it on. So for an epoch whose stake table is not in memory, a
//! signer uses SLH-DSA once its membership knows an SLH-DSA epoch at or below it.

use std::num::NonZeroU64;

use alloy::primitives::U256;
use hotshot_example_types::{
    dual_key::{DualKeyMembership, dual_key_validator, peer_config, switching_membership},
    node_types::TestTypesDualKey,
    storage_types::TestStorage,
};
use hotshot_types::{
    ValidatorConfig,
    consensus_pub_key::ConsensusPubKey,
    consensus_signature::ConsensusSignature,
    data::EpochNumber,
    drb::INITIAL_DRB_RESULT,
    epoch_membership::EpochMembershipCoordinator,
    signer::Signer,
    traits::{
        election::Membership,
        signature_key::{SchemeId, SignatureKey},
    },
};

type Validator = ValidatorConfig<TestTypesDualKey>;

/// The seed of the quorum validators.
const SEED: [u8; 32] = [9; 32];
/// The stakes of the quorum validators, by index.
const STAKES: [u64; 4] = [300, 100, 400, 200];
/// The indices of the quorum validators in the DA committee, in DA order.
const DA_INDICES: [usize; 2] = [3, 1];
const EPOCH_HEIGHT: u64 = 10;
/// The first epoch. It and the epoch after it hold stake tables from the start.
const FIRST_EPOCH: EpochNumber = EpochNumber::new(3);
/// The epoch from which the stake tables hold SLH-DSA keys, in most tests.
const SWITCH_EPOCH: EpochNumber = EpochNumber::new(6);
/// A switch epoch past every epoch a test registers: the chain stays BLS.
const NO_SWITCH: EpochNumber = EpochNumber::new(1000);
/// Epochs at or above [`SWITCH_EPOCH`] that no test registers.
const UNLOADED_SLH_DSA_EPOCHS: [u64; 3] = [8, 9, 50];
/// An epoch between the first two epochs and [`SWITCH_EPOCH`] that no test registers: its stake
/// table would hold BLS keys.
const UNLOADED_BLS_EPOCH: EpochNumber = EpochNumber::new(5);
const DATA: &[u8] = b"a consensus message";

/// At the start, with the switch after the first two epochs, the membership knows no SLH-DSA
/// epoch, and a registered BLS epoch does not change that.
#[test]
fn strict_membership_knows_no_slh_dsa_epoch_before_one_is_registered() {
    let membership = membership(SWITCH_EPOCH);
    assert_eq!(membership.first_slh_dsa_epoch(), None, "at the start");

    register(&membership, [5]);
    assert_eq!(
        membership.first_slh_dsa_epoch(),
        None,
        "after BLS epoch 5 is registered"
    );
}

/// With the switch at the first epoch or the epoch after it, the membership knows that epoch as
/// the first SLH-DSA epoch from the start.
#[test]
fn strict_membership_knows_a_switch_at_one_of_the_first_two_epochs_from_the_start() {
    for switch_epoch in [FIRST_EPOCH, FIRST_EPOCH + 1] {
        let membership = membership(switch_epoch);

        assert_eq!(
            membership.first_slh_dsa_epoch(),
            Some(switch_epoch),
            "switch at epoch {switch_epoch}"
        );
    }
}

/// Once the switch epoch and the epochs around it are registered, the first SLH-DSA epoch is the
/// switch epoch.
#[test]
fn strict_membership_answers_the_switch_epoch_once_it_is_registered() {
    let membership = membership(SWITCH_EPOCH);

    register(&membership, [5, 6, 7]);

    assert_eq!(membership.first_slh_dsa_epoch(), Some(SWITCH_EPOCH));
}

/// The first SLH-DSA epoch is the lowest registered SLH-DSA epoch: a lower one lowers it, a
/// higher one leaves it.
#[test]
fn strict_membership_answers_the_lowest_registered_slh_dsa_epoch() {
    let membership = membership(SWITCH_EPOCH);

    for (registered, expected) in [(8, 8), (7, 7), (10, 7), (6, 6), (9, 6)] {
        register(&membership, [registered]);
        assert_eq!(
            membership.first_slh_dsa_epoch(),
            Some(EpochNumber::new(expected)),
            "after epoch {registered} is registered"
        );
    }
}

/// With a switch past every registered epoch, the membership knows no SLH-DSA epoch.
#[test]
fn strict_membership_without_a_registered_slh_dsa_epoch_knows_none() {
    let membership = membership(NO_SWITCH);

    register(&membership, 5..=9);

    assert_eq!(membership.first_slh_dsa_epoch(), None);
}

/// For an epoch not in memory, at or above the first SLH-DSA epoch, a signer's key is its SLH-DSA
/// key.
#[test]
fn signer_id_for_an_epoch_not_in_memory_from_the_first_slh_dsa_epoch_is_the_slh_dsa_key() {
    let coordinator = coordinator(switched_membership());
    let quorum = quorum();

    for (index, validator) in quorum.iter().enumerate() {
        let signer = Signer::new(validator.private_key.clone(), coordinator.clone());
        for epoch in UNLOADED_SLH_DSA_EPOCHS.map(EpochNumber::new) {
            assert_not_in_memory(&coordinator, epoch);
            assert_eq!(
                *signer.id(Some(epoch)),
                form_key(validator, SchemeId::SlhDsa),
                "validator {index}, epoch {epoch}"
            );
        }
    }
}

/// For an epoch not in memory, at or above the first SLH-DSA epoch, a signer signs with SLH-DSA:
/// its SLH-DSA key validates the signature and its BLS key rejects it.
#[test]
fn signer_signs_with_slh_dsa_for_an_epoch_not_in_memory_from_the_first_slh_dsa_epoch() {
    let coordinator = coordinator(switched_membership());
    let validator = &quorum()[2];
    let signer = Signer::new(validator.private_key.clone(), coordinator.clone());

    for epoch in UNLOADED_SLH_DSA_EPOCHS.map(EpochNumber::new) {
        assert_not_in_memory(&coordinator, epoch);
        let signature = signer
            .sign(Some(epoch), DATA)
            .unwrap_or_else(|err| panic!("epoch {epoch}: the signer signs: {err}"));

        assert!(
            matches!(signature, ConsensusSignature::SlhDsa(_)),
            "epoch {epoch}: {signature:?}"
        );
        assert!(
            form_key(validator, SchemeId::SlhDsa).validate(&signature, DATA),
            "epoch {epoch}: the SLH-DSA key validates"
        );
        assert!(
            !form_key(validator, SchemeId::Bls).validate(&signature, DATA),
            "epoch {epoch}: the BLS key rejects"
        );
    }
}

/// For an epoch not in memory, below the first SLH-DSA epoch, a signer's key is its BLS key.
#[test]
fn signer_id_for_an_epoch_not_in_memory_below_the_first_slh_dsa_epoch_is_the_bls_key() {
    let coordinator = coordinator(switched_membership());
    assert_not_in_memory(&coordinator, UNLOADED_BLS_EPOCH);

    for (index, validator) in quorum().iter().enumerate() {
        let signer = Signer::new(validator.private_key.clone(), coordinator.clone());
        assert_eq!(
            *signer.id(Some(UNLOADED_BLS_EPOCH)),
            form_key(validator, SchemeId::Bls),
            "validator {index}"
        );
    }
}

/// For an epoch not in memory, below the first SLH-DSA epoch, a signer makes no SLH-DSA
/// signature. If it signs, its BLS key validates the signature.
#[test]
fn signer_makes_no_slh_dsa_signature_for_an_epoch_not_in_memory_below_the_first_slh_dsa_epoch() {
    let coordinator = coordinator(switched_membership());
    assert_not_in_memory(&coordinator, UNLOADED_BLS_EPOCH);
    let validator = &quorum()[2];
    let signer = Signer::new(validator.private_key.clone(), coordinator);

    if let Ok(signature) = signer.sign(Some(UNLOADED_BLS_EPOCH), DATA) {
        assert!(
            matches!(signature, ConsensusSignature::Bls(_)),
            "{signature:?}"
        );
        assert!(form_key(validator, SchemeId::Bls).validate(&signature, DATA));
    }
}

/// When the membership knows no SLH-DSA epoch, a signer's key for an epoch not in memory is its
/// BLS key.
#[test]
fn signer_id_for_an_epoch_not_in_memory_without_a_known_slh_dsa_epoch_is_the_bls_key() {
    let membership = membership(NO_SWITCH);
    register(&membership, 5..=7);
    let coordinator = coordinator(membership);
    let unloaded = [8, 9, 50].map(EpochNumber::new);

    for (index, validator) in quorum().iter().enumerate() {
        let signer = Signer::new(validator.private_key.clone(), coordinator.clone());
        for epoch in unloaded {
            assert_not_in_memory(&coordinator, epoch);
            assert_eq!(
                *signer.id(Some(epoch)),
                form_key(validator, SchemeId::Bls),
                "validator {index}, epoch {epoch}"
            );
        }
    }
}

/// While the membership knows an SLH-DSA epoch, an epoch in memory keeps the scheme of its own
/// stake table: BLS below the switch, SLH-DSA from it on.
#[test]
fn signer_for_an_epoch_in_memory_keeps_the_scheme_of_its_stake_table() {
    let membership = switched_membership();
    register(&membership, [7]);
    let coordinator = coordinator(membership);
    let validator = &quorum()[1];
    let signer = Signer::new(validator.private_key.clone(), coordinator);

    for (epoch, scheme) in [
        (FIRST_EPOCH, SchemeId::Bls),
        (FIRST_EPOCH + 1, SchemeId::Bls),
        (SWITCH_EPOCH, SchemeId::SlhDsa),
        (EpochNumber::new(7), SchemeId::SlhDsa),
    ] {
        assert_eq!(
            *signer.id(Some(epoch)),
            form_key(validator, scheme),
            "epoch {epoch}"
        );
        let signature = signer
            .sign(Some(epoch), DATA)
            .unwrap_or_else(|err| panic!("epoch {epoch}: the signer signs: {err}"));
        assert!(
            form_key(validator, scheme).validate(&signature, DATA),
            "epoch {epoch}: the {scheme:?} key validates"
        );
    }
}

/// For no epoch a signer uses the genesis stake table, which is BLS, also when the first epoch is
/// an SLH-DSA epoch.
#[test]
fn signer_for_no_epoch_uses_bls_when_an_slh_dsa_epoch_is_known() {
    let coordinator = coordinator(membership(FIRST_EPOCH));
    let validator = &quorum()[0];
    let signer = Signer::new(validator.private_key.clone(), coordinator);

    assert_eq!(*signer.id(None), form_key(validator, SchemeId::Bls));
    let signature = signer
        .sign(None, DATA)
        .unwrap_or_else(|err| panic!("the signer signs: {err}"));
    assert!(
        matches!(signature, ConsensusSignature::Bls(_)),
        "{signature:?}"
    );
    assert!(form_key(validator, SchemeId::Bls).validate(&signature, DATA));
}

/// Four quorum validators of [`SEED`] with [`STAKES`].
fn quorum() -> Vec<Validator> {
    (0..STAKES.len())
        .map(|index| {
            dual_key_validator(
                SEED,
                index as u64,
                U256::from(STAKES[index]),
                DA_INDICES.contains(&index),
            )
        })
        .collect()
}

/// A membership of [`quorum`] that switches to SLH-DSA keys at `switch_epoch`. Only the first
/// two epochs hold stake tables.
fn membership(switch_epoch: EpochNumber) -> DualKeyMembership {
    let quorum = quorum();
    let da = DA_INDICES.map(|index| quorum[index].clone()).to_vec();
    switching_membership(&quorum, &da, EPOCH_HEIGHT, FIRST_EPOCH, switch_epoch)
}

/// A membership that switches at [`SWITCH_EPOCH`], with that epoch registered: its first SLH-DSA
/// epoch is [`SWITCH_EPOCH`]. [`UNLOADED_BLS_EPOCH`] and [`UNLOADED_SLH_DSA_EPOCHS`] are not in
/// memory.
fn switched_membership() -> DualKeyMembership {
    let membership = membership(SWITCH_EPOCH);
    register(&membership, [*SWITCH_EPOCH]);
    membership
}

fn register(membership: &DualKeyMembership, epochs: impl IntoIterator<Item = u64>) {
    for epoch in epochs {
        membership.register_epoch(EpochNumber::new(epoch), INITIAL_DRB_RESULT);
    }
}

fn coordinator(membership: DualKeyMembership) -> EpochMembershipCoordinator<TestTypesDualKey> {
    EpochMembershipCoordinator::new(
        membership,
        NonZeroU64::new(EPOCH_HEIGHT).unwrap(),
        &TestStorage::<TestTypesDualKey>::default(),
    )
}

fn assert_not_in_memory(
    coordinator: &EpochMembershipCoordinator<TestTypesDualKey>,
    epoch: EpochNumber,
) {
    assert!(
        coordinator.membership().snapshot(epoch).is_none(),
        "setup: epoch {epoch} is not in memory"
    );
}

/// The key that names `validator` in a stake table of `scheme`.
fn form_key(validator: &Validator, scheme: SchemeId) -> ConsensusPubKey {
    peer_config(validator, scheme).stake_table_entry.stake_key
}
