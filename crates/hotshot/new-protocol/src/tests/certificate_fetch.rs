//! How a node takes the answer of a peer it asked for a certificate.
//!
//! A peer that holds a certificate the node lacks announces it once, and
//! serves it to the node once. The node asks it after the grace period and
//! waits [`FETCH_RETRY`] before it asks others too. These tests send the
//! hints and answers as the peer, and watch what reaches consensus.

use std::{marker::PhantomData, time::Duration};

use committable::Commitment;
use hotshot_example_types::node_types::TestTypes;
use hotshot_types::{
    data::{EpochNumber, ViewNumber},
    signature_key::BLSPubKey,
    simple_certificate::{Certificate1, Certificate2, LightClientStateUpdateCertificateV2},
    simple_vote::{QuorumData2, Vote2Data},
    traits::signature_key::SignatureKey,
    vote::HasViewNumber,
};
use tokio::time::timeout;

use super::common::{
    assertions::{any, is_cert2, is_epoch_root_certificates},
    harness::TestHarness,
    utils::{TEST_DRB_RESULT, TestData, build_timeout_cert, timeout_cert_input},
};
use crate::{
    cert_fetch::{FETCH_GRACE, FETCH_RETRY, Wanted},
    cert_verifier::ValidCert,
    consensus::{ConsensusInput, DECIDE_BUFFER},
    message::{
        ConsensusMessage, Message, MessageType, Validated,
        certificate::{CertificateFetchMessage, EpochRootCertificate1, FetchedCertificate},
    },
};

/// The peer that announces the certificates, and is asked for them.
fn peer() -> BLSPubKey {
    BLSPubKey::generated_from_seed_indexed([0; 32], 1).0
}

fn from_peer(fetch: CertificateFetchMessage<TestTypes>) -> Message<TestTypes, Validated> {
    Message {
        sender: peer(),
        message_type: MessageType::CertificateFetch(fetch),
    }
}

/// A certificate of epoch 3, whose stake table no harness has loaded. The
/// verifier holds it until one is: it never checks the missing signatures.
fn parked() -> Certificate2<TestTypes> {
    let data = Vote2Data {
        leaf_commit: Commitment::from_raw([7; 32]),
        epoch: EpochNumber::new(3),
        block_number: 25,
    };
    let view = ViewNumber::new(5);
    Certificate2::new(data, Commitment::from_raw([9; 32]), view, None, PhantomData)
}

/// The `Certificate1` of an epoch root of epoch 3 and its state certificate,
/// which the verifier holds as it holds [`parked`].
fn parked_root() -> EpochRootCertificate1<TestTypes> {
    let data = QuorumData2 {
        leaf_commit: Commitment::from_raw([7; 32]),
        epoch: Some(EpochNumber::new(3)),
        block_number: Some(25),
    };
    let view = ViewNumber::new(5);
    EpochRootCertificate1 {
        cert1: Certificate1::new(data, Commitment::from_raw([9; 32]), view, None, PhantomData),
        state_cert: LightClientStateUpdateCertificateV2::genesis(),
    }
}

/// An answer that comes after the peer's deadline still reaches consensus.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_answer_reaches_consensus() {
    let certified = TestData::new(1).await.views.swap_remove(0);
    let answer = FetchedCertificate::Certificate2(certified.cert2);
    let mut harness = TestHarness::new(0).await;

    harness.message(from_peer(CertificateFetchMessage::Hint(answer.id())));
    harness
        .process_for(FETCH_GRACE + FETCH_RETRY + FETCH_GRACE)
        .await;
    harness.message(from_peer(CertificateFetchMessage::Response(answer)));

    timeout(
        Duration::from_secs(10),
        harness.process_until(|inputs| any(inputs, is_cert2)),
    )
    .await
    .expect("the late answer reaches consensus");
}

/// Catch-up can bring the root QC during the grace period. The node must
/// still ask the announcer for the pair to propose on the root.
#[tokio::test(flavor = "multi_thread")]
async fn an_advance_during_grace_keeps_the_root_fetch_alive() {
    let root = TestData::epoch_root().await;
    let answer = FetchedCertificate::EpochRootCertificate1(Box::new(EpochRootCertificate1 {
        cert1: root.cert1.clone(),
        state_cert: root.state_cert.unwrap(),
    }));
    let id = answer.id();
    let mut harness = TestHarness::new(0).await;

    harness.message(from_peer(CertificateFetchMessage::Hint(id)));
    harness.apply_and_process(ConsensusInput::AdvanceView(ValidCert::new(
        root.cert1, id.epoch,
    )));
    assert!(
        harness
            .coordinator()
            .consensus()
            .cert1_in(id.view, id.epoch)
            .is_some()
    );

    harness.process_for(2 * FETCH_GRACE).await;
    harness.message(from_peer(CertificateFetchMessage::Response(answer)));
    timeout(
        Duration::from_secs(10),
        harness.process_until(|inputs| any(inputs, is_epoch_root_certificates)),
    )
    .await
    .expect("the pair reaches consensus");
}

/// A timeout certificate advances the local view without advancing the
/// decide floor. Only the request within the vote2 tally window survives.
#[tokio::test(flavor = "multi_thread")]
async fn a_timeout_retires_only_fetches_outside_the_window() {
    let views = TestData::new(2).await.views;
    let old = FetchedCertificate::Certificate2(views[0].cert2.clone());
    let recent = FetchedCertificate::Certificate2(views[1].cert2.clone());
    let mut harness = TestHarness::new(0).await;
    for id in [old.id(), recent.id()] {
        harness.message(from_peer(CertificateFetchMessage::Hint(id)));
    }
    harness.process_for(2 * FETCH_GRACE).await;

    let epoch = old.id().epoch;
    let membership = harness.membership().membership_for_epoch(epoch).unwrap();
    let tc = build_timeout_cert(
        old.id().view + DECIDE_BUFFER,
        epoch,
        &membership,
        &views[0].leader_private_key,
    );
    harness.apply_and_process(timeout_cert_input(tc));
    assert_eq!(harness.current_view(), recent.id().view + DECIDE_BUFFER);

    harness.message(from_peer(CertificateFetchMessage::Response(old)));
    harness.message(from_peer(CertificateFetchMessage::Response(recent)));
    let inputs = harness.process_for(Duration::from_secs(1)).await;
    let delivered: Vec<_> = inputs
        .iter()
        .filter_map(|input| match input {
            ConsensusInput::Certificate2(cert) => Some(cert.view_number()),
            _ => None,
        })
        .collect();
    assert_eq!(delivered, [views[1].view_number]);
}

/// A peer whose answer waits for the stake table of its epoch is not
/// silenced when its deadline passes: the node asks it for the next
/// certificate it announces, and takes that answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_whose_answer_awaits_its_stake_table_is_still_heard() {
    assert!(heard_after_answering(FetchedCertificate::Certificate2(parked())).await);
}

/// What a fetch is told of a certificate the node holds a copy of: that the
/// copy awaits its stake table, until that is loaded. From then on another
/// copy would be verified, though the verifier has not tried this one again.
#[tokio::test]
async fn a_held_copy_awaits_its_stake_table_until_it_is_loaded() {
    let id = FetchedCertificate::Certificate2(parked()).id();
    let mut harness = TestHarness::new(0).await;
    let wanted = |harness: &TestHarness| {
        harness
            .coordinator()
            .wanted_for_fetch(id.kind, id.view, id.epoch)
    };
    assert_eq!(wanted(&harness), Wanted::Yes);

    harness.message(Message::<TestTypes, Validated> {
        sender: peer(),
        message_type: MessageType::Consensus(ConsensusMessage::Certificate2(parked(), peer())),
    });
    assert_eq!(wanted(&harness), Wanted::AwaitingStakeTable);

    harness
        .membership()
        .membership()
        .register_epoch(id.epoch, TEST_DRB_RESULT);
    assert_eq!(wanted(&harness), Wanted::Verifying);
}

/// The `Certificate1` of an epoch root awaits its stake table in either of
/// its verifiers: a relayed copy in one, and a fetched copy, which comes with
/// its state certificate, in the other.
#[tokio::test(flavor = "multi_thread")]
async fn held_copies_of_a_root_certificate1_await_its_stake_table() {
    let root = parked_root();
    let cert1 = root.cert1.clone();
    let answer = FetchedCertificate::EpochRootCertificate1(Box::new(root));
    let id = answer.id();
    let mut harness = TestHarness::new(0).await;
    let wanted = |harness: &TestHarness| {
        harness
            .coordinator()
            .wanted_for_fetch(id.kind, id.view, id.epoch)
    };

    harness.message(from_peer(CertificateFetchMessage::Hint(id)));
    harness.process_for(2 * FETCH_GRACE).await;
    assert_eq!(wanted(&harness), Wanted::Yes);
    harness.message(from_peer(CertificateFetchMessage::Response(answer)));
    assert_eq!(wanted(&harness), Wanted::AwaitingStakeTable, "fetched");

    harness.message(Message::<TestTypes, Validated> {
        sender: peer(),
        message_type: MessageType::Consensus(ConsensusMessage::Certificate1(cert1, peer())),
    });
    assert_eq!(wanted(&harness), Wanted::AwaitingStakeTable, "and relayed");

    harness
        .membership()
        .membership()
        .register_epoch(id.epoch, TEST_DRB_RESULT);
    assert_eq!(wanted(&harness), Wanted::Verifying);
}

/// A peer whose epoch root answer awaits its stake table is still heard too.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_whose_epoch_root_answer_awaits_its_stake_table_is_still_heard() {
    let parked = Box::new(parked_root());

    assert!(heard_after_answering(FetchedCertificate::EpochRootCertificate1(parked)).await);
}

/// A peer whose answer the verifier rejects is silenced: the node does not
/// ask it for the next certificate it announces, and drops that answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_whose_answer_is_rejected_is_silenced() {
    let views = TestData::new(2).await.views;
    let mut forged = views[1].cert2.clone();
    forged.signatures = views[0].cert2.signatures.clone();

    assert!(!heard_after_answering(FetchedCertificate::Certificate2(forged)).await);
}

/// So is a peer that answers a request for the `Certificate1` of an epoch
/// root with the certificate alone: the node drops it, and at the peer's
/// deadline has no copy left to verify.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_that_answers_with_a_root_certificate1_alone_is_silenced() {
    let root = TestData::epoch_root().await;

    assert!(!heard_after_answering(FetchedCertificate::Certificate1(root.cert1)).await);
}

/// Have the peer announce `first` and answer with it when asked, then let
/// its deadline pass, then have it announce a valid `Certificate2` of view 1
/// and answer with that. Whether that second answer reaches consensus.
async fn heard_after_answering(first: FetchedCertificate<TestTypes>) -> bool {
    let next = TestData::new(1).await.views.swap_remove(0).cert2;
    assert_ne!(first.id().view, next.view_number(), "setup: two fetches");
    let mut harness = TestHarness::new(0).await;

    harness.message(from_peer(CertificateFetchMessage::Hint(first.id())));
    harness.process_for(2 * FETCH_GRACE).await;
    harness.message(from_peer(CertificateFetchMessage::Response(first)));
    let before_deadline = harness.process_for(FETCH_RETRY).await;
    assert!(
        !any(&before_deadline, is_cert2),
        "setup: the first answer is not the certificate"
    );

    let next = FetchedCertificate::Certificate2(next);
    harness.message(from_peer(CertificateFetchMessage::Hint(next.id())));
    harness.process_for(2 * FETCH_GRACE).await;
    harness.message(from_peer(CertificateFetchMessage::Response(next)));
    let inputs = harness.process_for(Duration::from_secs(1)).await;
    any(
        &inputs,
        |input| matches!(input, ConsensusInput::Certificate2(cert) if cert.view_number() == ViewNumber::new(1)),
    )
}
