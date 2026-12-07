//! `Signer::sign_or_placeholder`: a BLS epoch signs as `Signer::sign` does, an SLH-DSA epoch gives
//! the placeholder signature without signing.
//!
//! The memberships switch from the BLS keys of their validators to their SLH-DSA keys at
//! [`SWITCH_EPOCH`].

use std::num::NonZeroU64;

use alloy::primitives::U256;
use hotshot_example_types::{
    dual_key::{DualKeyMembership, dual_key_validator, peer_config, switching_membership},
    membership::TestableMembership,
    node_types::TestTypesDualKey,
    storage_types::TestStorage,
};
use hotshot_types::{
    ValidatorConfig,
    consensus_pub_key::ConsensusPubKey,
    consensus_signature::{ConsensusPrivKey, ConsensusSignature},
    data::EpochNumber,
    drb::INITIAL_DRB_RESULT,
    epoch_membership::EpochMembershipCoordinator,
    signer::Signer,
    traits::signature_key::{SchemeId, SignatureKey},
};

type Validator = ValidatorConfig<TestTypesDualKey>;

const SEED: [u8; 32] = [9; 32];
const STAKES: [u64; 4] = [300, 100, 400, 200];
const EPOCH_HEIGHT: u64 = 10;
const FIRST_EPOCH: EpochNumber = EpochNumber::new(3);
const SWITCH_EPOCH: EpochNumber = EpochNumber::new(5);
/// The last epoch the memberships hold a stake table for: two past the switch.
const LAST_EPOCH: EpochNumber = EpochNumber::new(7);
/// An epoch whose stake table no membership here holds.
const EPOCH_WITHOUT_STAKE_TABLE: EpochNumber = EpochNumber::new(40);
const DATA: &[u8] = b"a proposal fetch request";

/// In a BLS epoch the result is the BLS signature `Signer::sign` makes, which the signer's key
/// for the epoch validates.
#[test]
fn sign_or_placeholder_in_a_bls_epoch_is_the_signature_of_sign() {
    let quorum = members();
    let signer = Signer::new(quorum[2].private_key.clone(), switching(&quorum));

    for epoch in [FIRST_EPOCH, SWITCH_EPOCH - 1] {
        let signature = signer
            .sign_or_placeholder(Some(epoch), DATA)
            .expect("a signature");

        assert!(
            matches!(signature, ConsensusSignature::Bls(_)),
            "epoch {epoch}: {signature:?}"
        );
        assert_eq!(
            signature,
            signer.sign(Some(epoch), DATA).unwrap(),
            "epoch {epoch}"
        );
        assert!(
            signer.id(Some(epoch)).validate(&signature, DATA),
            "epoch {epoch}"
        );
    }
}

#[test]
fn sign_or_placeholder_in_an_slh_dsa_epoch_is_the_placeholder() {
    let quorum = members();
    let signer = Signer::new(quorum[2].private_key.clone(), switching(&quorum));

    for epoch in [SWITCH_EPOCH, LAST_EPOCH] {
        let signature = signer
            .sign_or_placeholder(Some(epoch), DATA)
            .expect("the placeholder");

        assert_eq!(signature, ConsensusSignature::Placeholder, "epoch {epoch}");
    }
}

/// A node whose private key holds no SLH-DSA secret cannot sign in an SLH-DSA epoch, but still
/// gets the placeholder.
#[test]
fn sign_or_placeholder_in_an_slh_dsa_epoch_needs_no_slh_dsa_secret() {
    let quorum = members();
    let bls_only = ConsensusPrivKey::from(quorum[2].private_key.bls().clone());
    let signer = Signer::new(bls_only, switching(&quorum));
    assert!(
        signer.sign(Some(SWITCH_EPOCH), DATA).is_err(),
        "setup: a key without an SLH-DSA secret cannot sign in an SLH-DSA epoch"
    );

    for epoch in [SWITCH_EPOCH, LAST_EPOCH] {
        let signature = signer
            .sign_or_placeholder(Some(epoch), DATA)
            .expect("the placeholder");

        assert_eq!(signature, ConsensusSignature::Placeholder, "epoch {epoch}");
    }
}

/// An epoch whose stake table is not in memory signs with BLS, as `Signer::sign` does.
#[test]
fn sign_or_placeholder_for_an_epoch_without_a_stake_table_signs_with_bls() {
    let quorum = members();
    let signer = Signer::new(quorum[2].private_key.clone(), switching(&quorum));

    let signature = signer
        .sign_or_placeholder(Some(EPOCH_WITHOUT_STAKE_TABLE), DATA)
        .expect("a signature");

    assert!(
        matches!(signature, ConsensusSignature::Bls(_)),
        "{signature:?}"
    );
    assert_eq!(
        signature,
        signer.sign(Some(EPOCH_WITHOUT_STAKE_TABLE), DATA).unwrap()
    );
    assert!(form_key(&quorum[2], SchemeId::Bls).validate(&signature, DATA));
}

/// No epoch follows the genesis stake table: a BLS signature when it is a BLS table.
#[test]
fn sign_or_placeholder_without_an_epoch_signs_with_bls_under_a_bls_genesis_table() {
    let quorum = members();
    let signer = Signer::new(quorum[2].private_key.clone(), switching(&quorum));

    let signature = signer.sign_or_placeholder(None, DATA).expect("a signature");

    assert!(
        matches!(signature, ConsensusSignature::Bls(_)),
        "{signature:?}"
    );
    assert_eq!(signature, signer.sign(None, DATA).unwrap());
    assert!(form_key(&quorum[2], SchemeId::Bls).validate(&signature, DATA));
}

/// No epoch follows the genesis stake table: the placeholder when it is an SLH-DSA table.
#[test]
fn sign_or_placeholder_without_an_epoch_is_the_placeholder_under_an_slh_dsa_genesis_table() {
    let quorum = members();
    let signer = Signer::new(quorum[2].private_key.clone(), slh_dsa_genesis(&quorum));
    assert!(
        matches!(signer.sign(None, DATA), Ok(ConsensusSignature::SlhDsa(_))),
        "setup: the genesis stake table is an SLH-DSA table"
    );

    let signature = signer
        .sign_or_placeholder(None, DATA)
        .expect("the placeholder");

    assert_eq!(signature, ConsensusSignature::Placeholder);
}

/// Four quorum validators of [`SEED`] with [`STAKES`], all in the DA committee.
fn members() -> Vec<Validator> {
    (0..STAKES.len())
        .map(|index| dual_key_validator(SEED, index as u64, U256::from(STAKES[index]), true))
        .collect()
}

/// A membership of `quorum` that switches to SLH-DSA keys at [`SWITCH_EPOCH`], with a stake table
/// for every epoch from [`FIRST_EPOCH`] to [`LAST_EPOCH`].
fn switching(quorum: &[Validator]) -> EpochMembershipCoordinator<TestTypesDualKey> {
    let membership = switching_membership(quorum, quorum, EPOCH_HEIGHT, FIRST_EPOCH, SWITCH_EPOCH);
    for epoch in *FIRST_EPOCH + 2..=*LAST_EPOCH {
        membership.register_epoch(EpochNumber::new(epoch), INITIAL_DRB_RESULT);
    }
    coordinator(membership)
}

/// A membership of `quorum` whose genesis stake table names them by their SLH-DSA keys.
fn slh_dsa_genesis(quorum: &[Validator]) -> EpochMembershipCoordinator<TestTypesDualKey> {
    let peers: Vec<_> = quorum
        .iter()
        .map(|validator| peer_config(validator, SchemeId::SlhDsa))
        .collect();
    let membership = DualKeyMembership::new(
        peers.clone(),
        peers,
        form_key(&quorum[0], SchemeId::SlhDsa),
        EPOCH_HEIGHT,
        FIRST_EPOCH,
    );
    coordinator(membership)
}

fn coordinator(membership: DualKeyMembership) -> EpochMembershipCoordinator<TestTypesDualKey> {
    EpochMembershipCoordinator::new(
        membership,
        NonZeroU64::new(EPOCH_HEIGHT).unwrap(),
        &TestStorage::<TestTypesDualKey>::default(),
    )
}

/// The key that names `validator` in a stake table of `scheme`.
fn form_key(validator: &Validator, scheme: SchemeId) -> ConsensusPubKey {
    peer_config(validator, scheme).stake_table_entry.stake_key
}
