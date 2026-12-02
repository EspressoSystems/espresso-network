//! Whether the certificate verifier holds a copy of a certificate.
//!
//! A pulled certificate goes to the verifier, whose check can wait long for an
//! epoch's stake table. While the verifier holds a copy, a fetch waits for it
//! rather than ask the next announcer.

use committable::{Commitment, RawCommitmentBuilder};
use hotshot_example_types::node_types::TestTypes;
use hotshot_types::{
    data::{EpochNumber, Leaf2, ViewNumber},
    epoch_membership::EpochMembershipCoordinator,
    signature_key::BLSPubKey,
    simple_certificate::Certificate1,
    traits::signature_key::SignatureKey,
};

use crate::{
    cert_verifier::CertVerifier,
    helpers::{ViewEpoch, test_upgrade_lock},
    tests::common::utils::{TEST_DRB_RESULT, build_cert1, mock_membership},
};

/// The view of the certificates, in epoch 1, whose blocks are 1 to 10.
const VIEW: u64 = 12;
const EPOCH: u64 = 1;
const BLOCK: u64 = 10;

/// An epoch the verifier's stake tables do not have until a test adds it.
const UNKNOWN_EPOCH: u64 = 5;
/// A block of [`UNKNOWN_EPOCH`].
const UNKNOWN_EPOCH_BLOCK: u64 = 45;

type Verifier = CertVerifier<TestTypes, Certificate1<TestTypes>>;

#[tokio::test]
async fn a_key_never_given_is_not_held() {
    let mut verifier = verifier(mock_membership());
    let given = key(VIEW, EPOCH);
    assert!(!verifier.holds(given), "nothing was given yet");

    verifier.verify(sender(1), valid_cert(VIEW, EPOCH, BLOCK));
    assert!(verifier.holds(given), "setup: the given key is held");
    assert!(
        !verifier.holds(key(VIEW, EPOCH + 1)),
        "the same view in another epoch"
    );
    assert!(!verifier.holds(key(VIEW + 1, EPOCH)), "another view");
}

#[tokio::test]
async fn a_copy_being_checked_is_held_until_it_is_yielded() {
    let mut verifier = verifier(mock_membership());
    let cert = valid_cert(VIEW, EPOCH, BLOCK);

    assert_eq!(verifier.verify(sender(1), cert.clone()), None);
    assert!(verifier.holds(key(VIEW, EPOCH)), "its check runs");

    let valid = verifier.next().await.expect("the copy is valid");
    assert_eq!(valid.into_cert(), cert);
    assert!(
        !verifier.holds(key(VIEW, EPOCH)),
        "the valid copy was yielded"
    );

    verifier.verify(sender(2), cert);
    assert!(
        !verifier.holds(key(VIEW, EPOCH)),
        "a copy of a completed key is not checked"
    );
}

/// Another sender's copy waits while one is checked, and is checked when the
/// first proves invalid.
#[tokio::test]
async fn a_copy_waiting_for_a_check_is_held() {
    let mut verifier = verifier(mock_membership());
    let cert = valid_cert(VIEW, EPOCH, BLOCK);

    verifier.verify(sender(1), invalid_cert(VIEW, EPOCH, BLOCK));
    verifier.verify(sender(2), cert.clone());
    assert!(verifier.holds(key(VIEW, EPOCH)), "both copies are held");

    let valid = verifier.next().await.expect("the waiting copy is valid");
    assert_eq!(valid.into_cert(), cert);
    assert_eq!(verifier.num_invalid_certs(), 1, "setup: one copy failed");
    assert!(
        !verifier.holds(key(VIEW, EPOCH)),
        "the valid copy was yielded"
    );
}

#[tokio::test]
async fn a_key_whose_copies_all_proved_invalid_is_not_held() {
    let mut verifier = verifier(mock_membership());

    verifier.verify(sender(1), invalid_cert(VIEW, EPOCH, BLOCK));
    verifier.verify(sender(2), invalid_cert(VIEW, EPOCH, BLOCK));
    assert!(verifier.holds(key(VIEW, EPOCH)), "both copies are held");

    assert_eq!(verifier.next().await, None, "no copy is valid");
    assert_eq!(verifier.num_invalid_certs(), 2, "setup: both were checked");
    assert!(
        !verifier.holds(key(VIEW, EPOCH)),
        "no copy is left to check"
    );
}

/// A copy of an epoch whose stake table is not known is held until it is, and
/// checked then.
#[tokio::test]
async fn a_copy_waiting_for_its_epochs_stake_table_is_held() {
    let coordinator = mock_membership();
    let mut verifier = verifier(coordinator.clone());
    let cert = cert_of_unknown_epoch(VIEW);
    let parked = key(VIEW, UNKNOWN_EPOCH);

    assert_eq!(
        verifier.verify(sender(1), cert.clone()),
        Some(EpochNumber::new(UNKNOWN_EPOCH)),
        "setup: the epoch's stake table is not known"
    );
    assert!(verifier.holds(parked), "it waits for the stake table");
    assert_eq!(
        verifier.retry_pending(),
        vec![EpochNumber::new(UNKNOWN_EPOCH)],
        "setup: the stake table is still not known"
    );
    assert!(verifier.holds(parked), "it still waits for the stake table");

    coordinator
        .membership()
        .register_epoch(EpochNumber::new(UNKNOWN_EPOCH), TEST_DRB_RESULT);
    assert!(verifier.retry_pending().is_empty());
    assert!(verifier.holds(parked), "its check runs");
    let valid = verifier.next().await.expect("the copy is valid");
    assert_eq!(valid.into_cert(), cert);
    assert!(!verifier.holds(parked), "the valid copy was yielded");
}

#[tokio::test]
async fn a_key_completed_by_other_means_is_not_held() {
    let mut verifier = verifier(mock_membership());

    verifier.verify(sender(1), valid_cert(VIEW, EPOCH, BLOCK));
    verifier.verify(sender(2), valid_cert(VIEW, EPOCH, BLOCK));
    assert!(verifier.holds(key(VIEW, EPOCH)), "setup: the key is held");
    verifier.mark_completed(key(VIEW, EPOCH));
    assert!(!verifier.holds(key(VIEW, EPOCH)), "a key being checked");

    verifier.verify(sender(1), cert_of_unknown_epoch(VIEW));
    assert!(
        verifier.holds(key(VIEW, UNKNOWN_EPOCH)),
        "setup: the key is held"
    );
    verifier.mark_completed(key(VIEW, UNKNOWN_EPOCH));
    assert!(
        !verifier.holds(key(VIEW, UNKNOWN_EPOCH)),
        "a key waiting for its stake table"
    );
}

#[tokio::test]
async fn gc_past_a_key_drops_it() {
    let mut verifier = verifier(mock_membership());

    verifier.verify(sender(1), valid_cert(VIEW, EPOCH, BLOCK));
    verifier.verify(sender(2), valid_cert(VIEW, EPOCH, BLOCK));
    verifier.verify(sender(1), cert_of_unknown_epoch(VIEW));
    verifier.gc(key(VIEW, EPOCH));
    assert!(
        verifier.holds(key(VIEW, EPOCH)),
        "gc keeps the key at its floor"
    );
    assert!(
        verifier.holds(key(VIEW, UNKNOWN_EPOCH)),
        "gc keeps the keys above its floor"
    );

    verifier.gc(ViewEpoch::start(ViewNumber::new(VIEW + 1)));
    assert!(!verifier.holds(key(VIEW, EPOCH)), "a key being checked");
    assert!(
        !verifier.holds(key(VIEW, UNKNOWN_EPOCH)),
        "a key waiting for its stake table"
    );
}

fn verifier(coordinator: EpochMembershipCoordinator<TestTypes>) -> Verifier {
    CertVerifier::new(coordinator, test_upgrade_lock())
}

fn key(view: u64, epoch: u64) -> ViewEpoch {
    ViewEpoch(ViewNumber::new(view), EpochNumber::new(epoch))
}

fn sender(index: u64) -> BLSPubKey {
    BLSPubKey::generated_from_seed_indexed([0; 32], index).0
}

fn leaf(index: u64) -> Commitment<Leaf2<TestTypes>> {
    RawCommitmentBuilder::new("leaf").u64(index).finalize()
}

/// A `Certificate1` of `view` in `epoch` on a leaf of `block`, signed by the
/// committee `coordinator` has for `epoch`.
fn cert_by(
    coordinator: &EpochMembershipCoordinator<TestTypes>,
    view: u64,
    epoch: u64,
    block: u64,
    leaf_index: u64,
) -> Certificate1<TestTypes> {
    let epoch = EpochNumber::new(epoch);
    let membership = coordinator
        .membership_for_epoch(epoch)
        .expect("the epoch's committee is known");
    let (public_key, private_key) = BLSPubKey::generated_from_seed_indexed([0; 32], 0);
    build_cert1(
        leaf(leaf_index),
        epoch,
        block,
        &membership,
        ViewNumber::new(view),
        &public_key,
        &private_key,
    )
}

fn valid_cert(view: u64, epoch: u64, block: u64) -> Certificate1<TestTypes> {
    cert_by(&mock_membership(), view, epoch, block, block)
}

/// A certificate of the same key whose signatures are over another leaf.
fn invalid_cert(view: u64, epoch: u64, block: u64) -> Certificate1<TestTypes> {
    let mut cert = valid_cert(view, epoch, block);
    cert.signatures = cert_by(&mock_membership(), view, epoch, block, block + 1).signatures;
    cert
}

/// A valid certificate of `view` in [`UNKNOWN_EPOCH`], signed by the committee
/// that epoch has once it is known.
fn cert_of_unknown_epoch(view: u64) -> Certificate1<TestTypes> {
    let known = mock_membership();
    known
        .membership()
        .register_epoch(EpochNumber::new(UNKNOWN_EPOCH), TEST_DRB_RESULT);
    cert_by(
        &known,
        view,
        UNKNOWN_EPOCH,
        UNKNOWN_EPOCH_BLOCK,
        UNKNOWN_EPOCH_BLOCK,
    )
}
