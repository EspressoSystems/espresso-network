//! The epoch boundary under the certificate rule, and its recovery by re-vote.
//!
//! The last block `L` of epoch 1 is at view 10. The first block of epoch 2
//! needs a `Certificate2` over `L`. Under the certificate rule a node never
//! votes2 at a view it has sent a timeout vote for, so if `L`'s `Certificate1`
//! arrives after the nodes timed view 10 out, that `Certificate2` can never
//! form at view 10 (problem 3 of `epoch-boundary-stall.typ`). The leader of a
//! later view of epoch 1 asks for a re-vote instead: the committee votes1 and
//! then votes2 on `L`'s own vote data again, at that view, and the resulting
//! `Certificate2` commits `L`.

use committable::Commitment;
use hotshot_example_types::node_types::TestTypes;
use hotshot_types::{
    data::{EpochNumber, Leaf2, ViewNumber},
    message::UpgradeLock,
    signature_key::BLSPubKey,
    simple_certificate::TimeoutEvidence,
    simple_vote::LockView,
    traits::{block_contents::BlockHeader, signature_key::SignatureKey},
    vote::HasViewNumber,
};

use super::common::{
    assertions::{any, decides_view, is_proposal_certified, is_vote2_for_view},
    utils::{
        ConsensusHarness, TestData, build_cert1, build_cert2, build_timeout_cert3_with_lock,
        epoch_length, payload_requests, timeout_cert_input, timeout_cert_of,
    },
};
use crate::{
    cert_verifier::ValidCert,
    consensus::{ConsensusInput, ConsensusOutput, certificate_rule_admits, recorded::HeldKind},
    helpers::{proposal_commitment, test_timeout_epoch_lock},
    message::{
        Certificate1, Certificate2, EpochChangeMessage, Proposal, ProposalMessage, ReVote,
        ReVoteMessage, TimeoutVote,
    },
    outbox::Outbox,
    storage::{ActionKind, StorageOutput},
    tests::common::signing::test_signer,
};

const EPOCH_HEIGHT: u64 = 10;
/// Index into `TestData::views` of view 10, the last block of epoch 1.
const BOUNDARY: usize = 9;

fn view(v: u64) -> ViewNumber {
    ViewNumber::new(v)
}

fn epoch(e: u64) -> EpochNumber {
    EpochNumber::new(e)
}

/// The index of the test key that leads `view` in `epoch`.
fn leader_index(harness: &ConsensusHarness, view: ViewNumber, epoch: EpochNumber) -> u64 {
    let leader = harness
        .consensus
        .leader_of(view, epoch)
        .expect("the view has a leader");
    (0..10)
        .find(|i| BLSPubKey::generated_from_seed_indexed([0u8; 32], *i).0 == leader)
        .expect("the leader is a test key")
}

/// A node, run under the certificate rule, through views 1..=9 of epoch 1,
/// with the boundary block at view 10 proposed, voted on and paired with its
/// payload, but without its `Certificate1`.
async fn node_before_the_boundary_certificate(
    node_index: u64,
    test_data: &TestData,
    lock: UpgradeLock<TestTypes>,
) -> ConsensusHarness {
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], node_index).0;
    let mut harness = node_before_the_boundary_block(node_index, test_data, lock).await;
    let boundary = &test_data.views[BOUNDARY];
    harness
        .apply_pair(boundary.proposal_input_consensus(&node_key))
        .await;
    harness.apply(boundary.block_reconstructed_input()).await;
    harness
}

/// A node, run under the certificate rule, through views 1..=9 of epoch 1,
/// before the boundary block at view 10 is proposed.
async fn node_before_the_boundary_block(
    node_index: u64,
    test_data: &TestData,
    lock: UpgradeLock<TestTypes>,
) -> ConsensusHarness {
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], node_index).0;
    let mut harness = ConsensusHarness::new_with_upgrade_lock(node_index, EPOCH_HEIGHT, lock).await;
    for v in &test_data.views[..BOUNDARY] {
        harness
            .apply_pair(v.proposal_input_consensus(&node_key))
            .await;
        harness.apply(v.block_reconstructed_input()).await;
        harness.apply(v.cert1_input()).await;
        harness.apply(v.cert2_input()).await;
    }
    harness
}

fn vote2_views(harness: &ConsensusHarness) -> Vec<ViewNumber> {
    harness
        .outputs()
        .iter()
        .filter_map(|o| match o {
            ConsensusOutput::SendVote2(vote) => Some(vote.view_number()),
            _ => None,
        })
        .collect()
}

fn vote1_at(
    harness: &ConsensusHarness,
    v: ViewNumber,
) -> Option<&crate::message::Vote1<TestTypes>> {
    harness.outputs().iter().find_map(|o| match o {
        ConsensusOutput::SendVote1(vote) if vote.vote.view_number() == v => Some(vote),
        _ => None,
    })
}

fn last_timeout_vote(harness: &ConsensusHarness) -> Option<&TimeoutVote<TestTypes>> {
    harness
        .outputs()
        .iter()
        .filter_map(|o| match o {
            ConsensusOutput::SendTimeoutVote(vote, ..) => Some(vote),
            _ => None,
        })
        .last()
}

/// The timeout certificate of epoch 1 for `timed_out`, its signers all locked
/// on `lock`.
fn timeout_cert(
    harness: &ConsensusHarness,
    timed_out: ViewNumber,
    lock: Option<Certificate1<TestTypes>>,
) -> TimeoutEvidence<TestTypes> {
    timeout_cert_of(harness, epoch(1), timed_out, lock)
}

/// Problem 3: a `Certificate1` arriving after the timeout leaves the boundary
/// block without a commit at its own view, and a re-vote commits it.
#[tokio::test]
async fn late_certificate1_at_the_boundary_is_committed_by_a_revote() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let leaf = proposal_commitment(&boundary.proposal.data);
    let mut harness =
        node_before_the_boundary_certificate(0, &test_data, test_timeout_epoch_lock()).await;
    assert!(
        vote1_at(&harness, view(10)).is_some(),
        "setup: the node votes1 for the boundary block"
    );

    // Everyone times view 10 out before the block's certificate arrives.
    harness.apply(ConsensusInput::Timeout(view(10))).await;
    let vote = last_timeout_vote(&harness).expect("a timeout vote");
    let TimeoutVote::V3(vote) = vote else {
        panic!("the certificate rule signs the lock into the timeout vote");
    };
    assert_eq!(
        vote.vote().data.lock,
        Some(LockView::of(&test_data.views[BOUNDARY - 1].cert1)),
        "the timeout vote names the lock the node holds"
    );
    let lock_before = test_data.views[BOUNDARY - 1].cert1.clone();
    harness
        .apply(timeout_cert_input(timeout_cert(
            &harness,
            view(10),
            Some(lock_before),
        )))
        .await;
    assert_eq!(harness.consensus.current_view(), view(11));

    // The certificate arrives late: the node locks on the block but must not
    // vote2 at a view it timed out.
    harness.apply(boundary.cert1_input()).await;
    assert_eq!(
        harness.consensus.lock_view().map(|lock| lock.view),
        Some(view(10)),
        "the node locks on the late certificate"
    );
    assert!(
        !vote2_views(&harness).contains(&view(10)),
        "no vote2 at a view the node timed out"
    );

    // View 11 fails as well; the leader of view 12 asks for a re-vote.
    harness.apply(ConsensusInput::Timeout(view(11))).await;
    let tc11 = timeout_cert(&harness, view(11), Some(boundary.cert1.clone()));
    let TimeoutEvidence::V3(timeout) = tc11 else {
        unreachable!()
    };
    let leader = leader_index(&harness, view(12), epoch(1));
    let (_, leader_key) = BLSPubKey::generated_from_seed_indexed([0u8; 32], leader);
    let revote = ReVoteMessage::new(
        ReVote {
            view: view(12),
            epoch: epoch(1),
            cert1: boundary.cert1.clone(),
            timeout: Some(timeout),
        },
        &test_signer(&leader_key),
    )
    .unwrap();
    harness.apply(ConsensusInput::ReVote(revote)).await;

    let revote1 = vote1_at(&harness, view(12)).expect("the node votes1 on the re-vote");
    assert_eq!(
        revote1.vote.data, boundary.cert1.data,
        "on the block's own vote data"
    );

    // The re-vote's Certificate1 locks the node at view 12, and it votes2 there.
    let membership = harness
        .membership_coordinator
        .membership_for_epoch(epoch(1))
        .unwrap();
    let (_, sk) = BLSPubKey::generated_from_seed_indexed([0u8; 32], 0);
    let block = BlockHeader::<TestTypes>::block_number(&boundary.proposal.data.block_header);
    let cert1_12 = build_cert1(leaf, epoch(1), block, &membership, view(12), &sk);
    harness
        .apply(ConsensusInput::Certificate1(ValidCert::new(
            cert1_12.clone(),
            epoch(1),
        )))
        .await;
    assert_eq!(
        harness.consensus.lock_view().map(|lock| lock.view),
        Some(view(12))
    );
    assert!(
        vote2_views(&harness).contains(&view(12)),
        "the node votes2 on the re-vote"
    );

    // Its Certificate2 commits the boundary block, and the epoch changes.
    let cert2_12 = build_cert2(leaf, epoch(1), block, &membership, view(12), &sk);
    harness
        .apply(ConsensusInput::Certificate2(ValidCert::new(
            cert2_12.clone(),
            epoch(1),
        )))
        .await;
    let decided = harness.outputs().iter().find_map(|o| match o {
        ConsensusOutput::LeafDecided { leaves, cert2, .. }
            if leaves.first().is_some_and(|l| l.view_number() == view(10)) =>
        {
            Some(cert2.clone())
        },
        _ => None,
    });
    assert_eq!(
        decided.expect("the boundary block is decided"),
        Some(cert2_12.clone()),
        "by the re-vote's commit"
    );
    let epoch_change = harness
        .outputs()
        .iter()
        .find_map(|o| match o {
            ConsensusOutput::SendEpochChange(change) => Some(change.clone()),
            _ => None,
        })
        .expect("the epoch change is sent");
    assert_eq!(
        epoch_change.cert1.view_number(),
        view(10),
        "with the block's own Cert1"
    );
    assert_eq!(epoch_change.cert2, cert2_12, "and the re-vote's Cert2");
    assert!(epoch_change.well_formed(epoch_length(EPOCH_HEIGHT)).is_ok());
}

/// The leader side: a leader of epoch 1 entering a view by timeout, locked on
/// the boundary block without a commit of it, sends a re-vote request in
/// place of a proposal.
#[tokio::test]
async fn leader_requests_a_revote_for_an_uncommitted_boundary_block() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let probe =
        ConsensusHarness::new_with_upgrade_lock(0, EPOCH_HEIGHT, test_timeout_epoch_lock()).await;
    let leader = leader_index(&probe, view(12), epoch(1));
    let mut harness =
        node_before_the_boundary_certificate(leader, &test_data, test_timeout_epoch_lock()).await;

    harness.apply(ConsensusInput::Timeout(view(10))).await;
    let lock_before = test_data.views[BOUNDARY - 1].cert1.clone();
    harness
        .apply(timeout_cert_input(timeout_cert(
            &harness,
            view(10),
            Some(lock_before),
        )))
        .await;
    harness.apply(boundary.cert1_input()).await;
    harness.apply(ConsensusInput::Timeout(view(11))).await;
    harness
        .apply(timeout_cert_input(timeout_cert(
            &harness,
            view(11),
            Some(boundary.cert1.clone()),
        )))
        .await;

    let request = harness
        .outputs()
        .iter()
        .find_map(|o| match o {
            ConsensusOutput::SendReVote(request) => Some(request.clone()),
            _ => None,
        })
        .expect("the leader sends a re-vote request");
    assert_eq!(request.revote.view, view(12));
    assert_eq!(request.revote.epoch, epoch(1));
    assert_eq!(request.revote.cert1, boundary.cert1);
    assert!(
        request
            .revote
            .well_formed(epoch_length(EPOCH_HEIGHT))
            .is_ok()
    );
    let (leader_key, _) = BLSPubKey::generated_from_seed_indexed([0u8; 32], leader);
    assert!(request.signed_by(&leader_key));
    assert!(
        !harness.outputs().iter().any(|o| matches!(
            o,
            ConsensusOutput::SendProposal(p) if p.data.view_number == view(12)
        )),
        "and no proposal for the same view"
    );
}

/// A node that is not the leader of `view` in `e`, so that it sends no re-vote
/// request of its own there.
fn non_leader(harness: &ConsensusHarness, v: ViewNumber, e: EpochNumber) -> u64 {
    let leader = leader_index(harness, v, e);
    if leader == 0 { 1 } else { 0 }
}

/// A signed re-vote request from the leader of `revote.view` in epoch 1.
fn revote_from_leader(
    harness: &ConsensusHarness,
    revote: ReVote<TestTypes>,
) -> ConsensusInput<TestTypes> {
    let leader = leader_index(harness, revote.view, epoch(1));
    let (_, leader_key) = BLSPubKey::generated_from_seed_indexed([0u8; 32], leader);
    ConsensusInput::ReVote(ReVoteMessage::new(revote, &test_signer(&leader_key)).unwrap())
}

/// A timeout certificate a re-vote request carries is taken as one received on
/// its own: a duplicate still has its lock kept, which decides the block it
/// certifies once the node holds the block's `Certificate2`. The request's own
/// certificate is over the last block, and decides nothing here.
#[tokio::test]
async fn revote_request_keeps_a_duplicate_timeout_certificates_lock() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let block = &test_data.views[BOUNDARY - 1];
    let boundary = &test_data.views[BOUNDARY];
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, EPOCH_HEIGHT, test_timeout_epoch_lock()).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    harness
        .apply_pair(block.proposal_input_consensus(&node_key))
        .await;
    harness.apply(block.block_reconstructed_input()).await;
    harness.apply(block.cert2_input()).await;
    assert!(
        !any(harness.outputs(), |o| decides_view(o, 9)),
        "setup: no decide without the Certificate1"
    );

    harness
        .apply(ConsensusInput::TimeoutCertificate(ValidCert::new(
            timeout_cert(&harness, view(10), None),
            epoch(1),
        )))
        .await;
    let TimeoutEvidence::V3(timeout) = timeout_cert(&harness, view(10), Some(block.cert1.clone()))
    else {
        unreachable!("a lock-carrying certificate binds its epoch")
    };
    let revote = ReVote {
        view: view(11),
        epoch: epoch(1),
        cert1: boundary.cert1.clone(),
        timeout: Some(timeout),
    };
    revote
        .well_formed(epoch_length(EPOCH_HEIGHT))
        .expect("a well-formed re-vote request");
    harness.apply(revote_from_leader(&harness, revote)).await;

    assert!(any(harness.outputs(), |o| decides_view(o, 9)));
}

/// A timeout does not make the node ask for the payload of an epoch's last
/// block that it decided without the payload, when the block waiting on it is
/// the first of the next epoch: that block's vote1 does not check its parent.
#[tokio::test]
async fn timeout_fetches_no_payload_of_a_decided_last_block() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 2, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let first = &test_data.views[BOUNDARY + 1];
    let probe =
        ConsensusHarness::new_with_upgrade_lock(0, EPOCH_HEIGHT, test_timeout_epoch_lock()).await;
    // Not a leader of either block, which would hold its own block's payload.
    let node = (0..)
        .find(|n| {
            *n != leader_index(&probe, boundary.view_number, epoch(1))
                && *n != leader_index(&probe, first.view_number, epoch(2))
        })
        .expect("a node that leads neither view");
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], node).0;
    let mut harness =
        node_before_the_boundary_block(node, &test_data, test_timeout_epoch_lock()).await;
    // The last block of epoch 1 decided without its payload.
    harness
        .apply_pair(boundary.proposal_input_consensus(&node_key))
        .await;
    harness.apply(boundary.cert1_input()).await;
    harness.apply(boundary.cert2_input()).await;
    assert!(
        any(harness.outputs(), |o| decides_view(o, 10)),
        "setup: the last block is decided"
    );
    assert_eq!(
        harness.consensus.lock_view().map(|lock| lock.view),
        Some(view(9)),
        "setup: no lock on the last block, whose payload the node lacks"
    );
    harness
        .apply_pair(first.proposal_input_consensus(&node_key))
        .await;
    assert!(
        harness.consensus.proposal_at(view(11)).is_some(),
        "setup: the first block of the next epoch waits on it"
    );
    assert_eq!(
        payload_requests(&harness, view(10)),
        0,
        "setup: nothing asked for yet"
    );

    harness
        .apply(timeout_cert_input(timeout_cert_of(
            &harness,
            epoch(2),
            view(12),
            None,
        )))
        .await;

    assert_eq!(payload_requests(&harness, view(10)), 0);
}

/// A timeout certificate whose lock is a re-vote's certificate over an epoch's
/// last block, which this node decided without its payload, fetches no
/// payload: the block needs no vote, and its only child, the next epoch's
/// first block, does not check its parent.
#[tokio::test]
async fn revote_lock_over_a_decided_last_block_fetches_no_payload() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let leaf = proposal_commitment(&boundary.proposal.data);
    let probe =
        ConsensusHarness::new_with_upgrade_lock(0, EPOCH_HEIGHT, test_timeout_epoch_lock()).await;
    // Not the leader of the block, which would hold its own block's payload.
    let node = non_leader(&probe, boundary.view_number, epoch(1));
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], node).0;
    let mut harness =
        node_before_the_boundary_block(node, &test_data, test_timeout_epoch_lock()).await;
    harness
        .apply_pair(boundary.proposal_input_consensus(&node_key))
        .await;
    harness.apply(boundary.cert1_input()).await;
    harness.apply(boundary.cert2_input()).await;
    assert!(
        any(harness.outputs(), |o| decides_view(o, 10)),
        "setup: the last block is decided"
    );
    assert_eq!(
        harness.consensus.lock_view().map(|lock| lock.view),
        Some(view(9)),
        "setup: no lock on the last block, whose payload the node lacks"
    );
    assert_eq!(
        payload_requests(&harness, view(10)),
        0,
        "setup: nothing asked for yet"
    );

    let membership = harness
        .membership_coordinator
        .membership_for_epoch(epoch(1))
        .unwrap();
    let (_, sk) = BLSPubKey::generated_from_seed_indexed([0u8; 32], 0);
    let block = BlockHeader::<TestTypes>::block_number(&boundary.proposal.data.block_header);
    let cert1_12 = build_cert1(leaf, epoch(1), block, &membership, view(12), &sk);
    // Of epoch 1, which the node is still in: a lock of an epoch it has left
    // fetches nothing whatever its block.
    assert_eq!(harness.consensus.current_epoch(), epoch(1));
    let tc = timeout_cert(&harness, view(12), Some(cert1_12));
    harness.apply(timeout_cert_input(tc)).await;

    assert_eq!(payload_requests(&harness, view(10)), 0);
}

/// The last block of an epoch that a timeout certificate's lock asked for, and
/// that is decided as it arrives, has no payload fetched: once decided it
/// needs no vote, and its only child does not check its parent.
#[tokio::test]
async fn fetched_lock_block_decided_as_a_last_block_fetches_no_payload() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let probe =
        ConsensusHarness::new_with_upgrade_lock(0, EPOCH_HEIGHT, test_timeout_epoch_lock()).await;
    // Not the leader of the block, which would build its own block there.
    let node = non_leader(&probe, boundary.view_number, epoch(1));
    let mut harness =
        node_before_the_boundary_block(node, &test_data, test_timeout_epoch_lock()).await;
    harness.apply(boundary.cert2_input()).await;
    let tc = timeout_cert(&harness, view(10), Some(boundary.cert1.clone()));
    harness.apply(timeout_cert_input(tc)).await;
    assert!(
        fetches(&harness, boundary.cert1.data.leaf_commit),
        "setup: the lock asks for its block"
    );

    harness
        .apply(ConsensusInput::FetchedProposal(boundary.proposal_message()))
        .await;

    assert!(
        any(harness.outputs(), |o| decides_view(o, 10)),
        "setup: the block is decided as it arrives"
    );
    assert_eq!(payload_requests(&harness, view(10)), 0);
}

/// A leader that has decided the epoch's last block proposes the next
/// epoch's first block in the view after it, though it still holds the old
/// epoch's timeout certificate for that view and has not left the epoch
/// itself. The certificate is no evidence for a block of the next epoch, and a
/// block right after its parent's view needs none.
#[tokio::test]
async fn leader_proposes_the_first_block_despite_the_old_epochs_timeout_certificate() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let probe =
        ConsensusHarness::new_with_upgrade_lock(0, EPOCH_HEIGHT, test_timeout_epoch_lock()).await;
    let node = leader_index(&probe, view(11), epoch(2));
    assert_ne!(
        node,
        leader_index(&probe, view(10), epoch(1)),
        "setup: the node does not lead the boundary view too"
    );
    let mut harness =
        node_before_the_boundary_block(node, &test_data, test_timeout_epoch_lock()).await;
    harness.apply(boundary.cert2_input()).await;
    let tc = timeout_cert(&harness, view(10), Some(boundary.cert1.clone()));
    harness.apply(timeout_cert_input(tc)).await;
    harness
        .apply(ConsensusInput::FetchedProposal(boundary.proposal_message()))
        .await;
    assert!(
        any(harness.outputs(), |o| decides_view(o, 10)),
        "setup: the node decided the last block"
    );
    assert_eq!(
        harness.consensus.current_epoch(),
        epoch(1),
        "setup: and has not left its epoch"
    );

    let first = harness
        .outputs()
        .iter()
        .find_map(|o| match o {
            ConsensusOutput::SendProposal(p) if p.data.view_number == view(11) => Some(&p.data),
            _ => None,
        })
        .expect("the leader proposes in the view after the last block");
    assert_eq!(first.epoch, epoch(2));
    assert!(first.view_change_evidence.is_none());
}

/// The next epoch's first block that arrives before the last block of the
/// epoch gets its vote1 when an epoch change delivers the last block. Nothing
/// else for the first block's view may arrive to retry it.
#[tokio::test]
async fn first_block_gets_its_vote1_when_the_epoch_change_delivers_its_parent() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 2, EPOCH_HEIGHT).await;
    let (boundary, first) = (&test_data.views[BOUNDARY], &test_data.views[BOUNDARY + 1]);
    let probe =
        ConsensusHarness::new_with_upgrade_lock(0, EPOCH_HEIGHT, test_timeout_epoch_lock()).await;
    // Not the leader of either view, which would build its own block there.
    let node = (0..10)
        .find(|i| {
            *i != leader_index(&probe, boundary.view_number, epoch(1))
                && *i != leader_index(&probe, first.view_number, epoch(2))
        })
        .expect("ten nodes, two leaders");
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], node).0;
    let mut harness =
        node_before_the_boundary_block(node, &test_data, test_timeout_epoch_lock()).await;
    harness
        .apply_pair(first.proposal_input_consensus(&node_key))
        .await;
    assert!(
        vote1_at(&harness, first.view_number).is_none(),
        "setup: no vote1 on the first block without its parent"
    );

    // Applied by hand: the harness would answer the storage requests, and a
    // confirmation is an input that retries votes too.
    let mut outbox = Outbox::new();
    harness.consensus.apply(
        ConsensusInput::EpochChange(EpochChangeMessage::validated(
            boundary.cert1.clone(),
            boundary.cert2.clone(),
            boundary.proposal.data.clone(),
        )),
        &mut outbox,
    );
    assert!(
        harness
            .consensus
            .held_back()
            .iter()
            .any(|held| held.kind == HeldKind::Vote1 && held.key.0 == first.view_number),
        "the node decides on the first block's vote1 when the epoch change arrives"
    );
}

/// The same through the harness, which records the epoch change as a step of
/// the node's trace: the vote1 is owed in that step, and goes out once its
/// writes are confirmed.
#[tokio::test]
async fn first_block_vote1_on_an_epoch_change_is_recorded() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 2, EPOCH_HEIGHT).await;
    let (boundary, first) = (&test_data.views[BOUNDARY], &test_data.views[BOUNDARY + 1]);
    let probe =
        ConsensusHarness::new_with_upgrade_lock(0, EPOCH_HEIGHT, test_timeout_epoch_lock()).await;
    let node = (0..10)
        .find(|i| {
            *i != leader_index(&probe, boundary.view_number, epoch(1))
                && *i != leader_index(&probe, first.view_number, epoch(2))
        })
        .expect("ten nodes, two leaders");
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], node).0;
    let mut harness =
        node_before_the_boundary_block(node, &test_data, test_timeout_epoch_lock()).await;
    harness
        .apply_pair(first.proposal_input_consensus(&node_key))
        .await;
    assert!(
        vote1_at(&harness, first.view_number).is_none(),
        "setup: no vote1 on the first block without its parent"
    );

    harness
        .apply(ConsensusInput::EpochChange(EpochChangeMessage::validated(
            boundary.cert1.clone(),
            boundary.cert2.clone(),
            boundary.proposal.data.clone(),
        )))
        .await;
    assert!(
        vote1_at(&harness, first.view_number).is_some(),
        "the node votes on the first block once the epoch change delivers its parent"
    );
}

/// The same holds when the block is decided by a re-vote's `Certificate2` at a
/// later view, which its arrival also allows.
#[tokio::test]
async fn fetched_lock_block_decided_by_a_revote_fetches_no_payload() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let leaf = proposal_commitment(&boundary.proposal.data);
    let probe =
        ConsensusHarness::new_with_upgrade_lock(0, EPOCH_HEIGHT, test_timeout_epoch_lock()).await;
    // Not the leader of the block, which would build its own block there.
    let node = non_leader(&probe, boundary.view_number, epoch(1));
    let mut harness =
        node_before_the_boundary_block(node, &test_data, test_timeout_epoch_lock()).await;
    let membership = harness
        .membership_coordinator
        .membership_for_epoch(epoch(1))
        .unwrap();
    let (_, sk) = BLSPubKey::generated_from_seed_indexed([0u8; 32], 0);
    let block = BlockHeader::<TestTypes>::block_number(&boundary.proposal.data.block_header);
    let cert2_12 = build_cert2(leaf, epoch(1), block, &membership, view(12), &sk);
    harness
        .apply(ConsensusInput::Certificate2(ValidCert::new(
            cert2_12,
            epoch(1),
        )))
        .await;
    let tc = timeout_cert(&harness, view(10), Some(boundary.cert1.clone()));
    harness.apply(timeout_cert_input(tc)).await;
    assert!(
        fetches(&harness, boundary.cert1.data.leaf_commit),
        "setup: the lock asks for its block"
    );

    harness
        .apply(ConsensusInput::FetchedProposal(boundary.proposal_message()))
        .await;

    assert!(
        any(harness.outputs(), |o| decides_view(o, 10)),
        "setup: the block is decided as it arrives"
    );
    assert_eq!(payload_requests(&harness, view(10)), 0);
}

/// The boundary certificate is persisted once, however often a timeout
/// certificate brings it again as its lock.
#[tokio::test]
async fn boundary_certificate_is_persisted_once() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let mut harness =
        node_before_the_boundary_certificate(0, &test_data, test_timeout_epoch_lock()).await;
    let persisted = |harness: &ConsensusHarness| {
        harness
            .outputs()
            .iter()
            .filter(|o| matches!(o, ConsensusOutput::PersistBoundaryQc(_)))
            .count()
    };
    // Locked on the block's own certificate, without a vote2: view 10 timed out.
    harness.apply(ConsensusInput::Timeout(view(10))).await;
    let lock = test_data.views[BOUNDARY - 1].cert1.clone();
    harness
        .apply(timeout_cert_input(timeout_cert(
            &harness,
            view(10),
            Some(lock),
        )))
        .await;
    harness.apply(boundary.cert1_input()).await;
    assert_eq!(
        harness.consensus.lock_view().map(|lock| lock.view),
        Some(view(10))
    );
    assert!(!vote2_views(&harness).contains(&view(10)));
    assert_eq!(persisted(&harness), 1, "setup: persisted with the lock");

    let tc = timeout_cert(&harness, view(11), Some(boundary.cert1.clone()));
    harness.apply(timeout_cert_input(tc)).await;

    assert_eq!(persisted(&harness), 1);
}

/// A block's own `Certificate1` decides it through a re-vote's `Certificate2`
/// at a later view whatever message carries it: here one that advances the
/// node's view.
#[tokio::test]
async fn own_certificate1_advancing_the_view_decides_a_revoted_block() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let leaf = proposal_commitment(&boundary.proposal.data);
    let mut harness =
        node_before_the_boundary_certificate(0, &test_data, test_timeout_epoch_lock()).await;
    let membership = harness
        .membership_coordinator
        .membership_for_epoch(epoch(1))
        .unwrap();
    let (_, sk) = BLSPubKey::generated_from_seed_indexed([0u8; 32], 0);
    let block = BlockHeader::<TestTypes>::block_number(&boundary.proposal.data.block_header);
    let cert2_12 = build_cert2(leaf, epoch(1), block, &membership, view(12), &sk);
    harness
        .apply(ConsensusInput::Certificate2(ValidCert::new(
            cert2_12,
            epoch(1),
        )))
        .await;
    assert!(
        !any(harness.outputs(), |o| decides_view(o, 10)),
        "setup: no decide without a Certificate1 over the block"
    );

    harness
        .apply(ConsensusInput::AdvanceView(ValidCert::new(
            boundary.cert1.clone(),
            epoch(1),
        )))
        .await;

    assert!(any(harness.outputs(), |o| decides_view(o, 10)));
}

/// A re-vote request for a view the node has left, by a timeout certificate it
/// received but did not sign, still gets a vote1.
///
/// The specification permits it: a vote1 may be for a view no later than the
/// node's, and is owed only in the view the node is in. A late vote1 can still
/// help nodes that have not left the view form the `Certificate1`.
#[tokio::test]
async fn revote_for_a_view_left_still_gets_a_vote1() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let probe =
        ConsensusHarness::new_with_upgrade_lock(0, EPOCH_HEIGHT, test_timeout_epoch_lock()).await;
    let node = non_leader(&probe, view(11), epoch(1));
    let mut harness =
        node_before_the_boundary_certificate(node, &test_data, test_timeout_epoch_lock()).await;
    harness.apply(boundary.cert1_input()).await;
    harness
        .apply(timeout_cert_input(timeout_cert(
            &harness,
            view(11),
            Some(boundary.cert1.clone()),
        )))
        .await;
    assert_eq!(
        harness.consensus.current_view(),
        view(12),
        "setup: the node left view 11"
    );

    let revote = revote_from_leader(
        &harness,
        ReVote {
            view: view(11),
            epoch: epoch(1),
            cert1: boundary.cert1.clone(),
            timeout: None,
        },
    );
    harness.apply(revote).await;
    assert!(
        vote1_at(&harness, view(11)).is_some(),
        "a vote1 in a view left"
    );
}

/// A re-vote request for a view the node timed out gets no vote1.
#[tokio::test]
async fn revote_for_a_timed_out_view_gets_no_vote1() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let probe =
        ConsensusHarness::new_with_upgrade_lock(0, EPOCH_HEIGHT, test_timeout_epoch_lock()).await;
    let node = non_leader(&probe, view(11), epoch(1));
    let mut harness =
        node_before_the_boundary_certificate(node, &test_data, test_timeout_epoch_lock()).await;
    harness.apply(boundary.cert1_input()).await;
    harness.apply(ConsensusInput::Timeout(view(11))).await;
    assert!(
        last_timeout_vote(&harness).is_some(),
        "setup: the node timed view 11 out"
    );

    let revote = revote_from_leader(
        &harness,
        ReVote {
            view: view(11),
            epoch: epoch(1),
            cert1: boundary.cert1.clone(),
            timeout: None,
        },
    );
    harness.apply(revote).await;
    assert!(
        vote1_at(&harness, view(11)).is_none(),
        "no vote1 in a view timed out"
    );
}

/// A re-vote request naming a certificate earlier than its timeout
/// certificate's lock, over another block, gets no vote1: the lock may be on a
/// branch without the block.
#[tokio::test]
async fn revote_behind_its_timeout_certificates_lock_gets_no_vote1() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let probe =
        ConsensusHarness::new_with_upgrade_lock(0, EPOCH_HEIGHT, test_timeout_epoch_lock()).await;
    let node = non_leader(&probe, view(12), epoch(1));
    let mut harness =
        node_before_the_boundary_certificate(node, &test_data, test_timeout_epoch_lock()).await;
    harness.apply(boundary.cert1_input()).await;
    // A lock at view 11 over another last block of epoch 1.
    let membership = harness
        .membership_coordinator
        .membership_for_epoch(epoch(1))
        .unwrap();
    let (_, sk) = BLSPubKey::generated_from_seed_indexed([0u8; 32], 0);
    let block = BlockHeader::<TestTypes>::block_number(&boundary.proposal.data.block_header);
    let other = proposal_commitment(&test_data.views[BOUNDARY - 1].proposal.data);
    let lock = build_cert1(other, epoch(1), block, &membership, view(11), &sk);
    let TimeoutEvidence::V3(timeout) = timeout_cert(&harness, view(11), Some(lock)) else {
        unreachable!()
    };

    let revote = revote_from_leader(
        &harness,
        ReVote {
            view: view(12),
            epoch: epoch(1),
            cert1: boundary.cert1.clone(),
            timeout: Some(timeout),
        },
    );
    harness.apply(revote).await;
    assert!(
        vote1_at(&harness, view(12)).is_none(),
        "no vote1 behind the lock"
    );
}

/// The first block of an epoch naming its parent by a re-vote's certificate,
/// not by the parent's own at its view, gets no vote1.
#[tokio::test]
async fn first_block_naming_a_revotes_certificate_gets_no_vote1() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 2, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let first = &test_data.views[BOUNDARY + 1];
    let mut harness =
        node_before_the_boundary_certificate(0, &test_data, test_timeout_epoch_lock()).await;
    harness.apply(boundary.cert1_input()).await;

    // The first block of epoch 2 at view 12, built on the re-vote at view 11.
    let (cert1_11, cert2_11) = revote_certs(&harness, &test_data, view(11));
    let mut proposal = first.proposal_message();
    proposal.proposal.data.view_number = view(12);
    proposal.proposal.data.justify_qc = cert1_11;
    proposal.proposal.data.next_epoch_justify_qc = Some(cert2_11);
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let mut share = first.vid_share_for(&node_key);
    share.view_number = view(12);
    let leader = leader_index(&harness, view(12), epoch(2));
    let leader_key = BLSPubKey::generated_from_seed_indexed([0u8; 32], leader).0;
    harness
        .apply_pair((
            ConsensusInput::Proposal(leader_key, proposal),
            ConsensusInput::VidShare(share),
        ))
        .await;
    harness.apply(first.block_reconstructed_input()).await;

    assert!(
        !harness.outputs().iter().any(|o| matches!(
            o,
            ConsensusOutput::SendVote1(vote)
                if vote.vote.view_number() == view(12) && vote.vote.data.epoch == Some(epoch(2))
        )),
        "no vote1 on a first block whose parent is not named at its own view"
    );
}

/// The leader of the view after the boundary block asks for a re-vote as soon
/// as it can lock on the block, without waiting for the view to time out.
#[tokio::test]
async fn leader_requests_a_revote_in_the_view_after_the_boundary() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let probe =
        ConsensusHarness::new_with_upgrade_lock(0, EPOCH_HEIGHT, test_timeout_epoch_lock()).await;
    let leader = leader_index(&probe, view(11), epoch(1));
    let mut harness =
        node_before_the_boundary_certificate(leader, &test_data, test_timeout_epoch_lock()).await;
    harness.apply(boundary.cert1_input()).await;

    let request = harness
        .outputs()
        .iter()
        .find_map(|o| match o {
            ConsensusOutput::SendReVote(request) => Some(request.clone()),
            _ => None,
        })
        .expect("the leader sends a re-vote request");
    assert_eq!(request.revote.view, view(11));
    assert_eq!(request.revote.epoch, epoch(1));
    assert_eq!(request.revote.cert1, boundary.cert1);
    assert!(request.revote.timeout.is_none());
    assert!(
        request
            .revote
            .well_formed(epoch_length(EPOCH_HEIGHT))
            .is_ok()
    );
}

/// A re-vote's `Certificate1` without a commit is grounds for another re-vote
/// in the view after it, without a timeout certificate: one that the others
/// received only after timing its view out cannot be committed at its own view.
#[tokio::test]
async fn leader_requests_a_revote_in_the_view_after_a_revotes_certificate() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let probe =
        ConsensusHarness::new_with_upgrade_lock(0, EPOCH_HEIGHT, test_timeout_epoch_lock()).await;
    let leader = leader_index(&probe, view(13), epoch(1));
    let mut harness =
        node_before_the_boundary_certificate(leader, &test_data, test_timeout_epoch_lock()).await;
    harness.apply(boundary.cert1_input()).await;
    let (cert1_12, _) = revote_certs(&harness, &test_data, view(12));
    harness
        .apply(ConsensusInput::Certificate1(ValidCert::new(
            cert1_12.clone(),
            epoch(1),
        )))
        .await;

    let request = harness
        .outputs()
        .iter()
        .find_map(|o| match o {
            ConsensusOutput::SendReVote(request) if request.revote.view == view(13) => {
                Some(request.clone())
            },
            _ => None,
        })
        .expect("the leader sends a re-vote request");
    assert_eq!(request.revote.cert1, cert1_12);
    assert!(request.revote.timeout.is_none());
    assert!(
        request
            .revote
            .well_formed(epoch_length(EPOCH_HEIGHT))
            .is_ok()
    );
}

/// A node votes1 on a re-vote request naming a re-vote's `Certificate1`, with
/// the block's own vote data.
#[tokio::test]
async fn node_votes_on_a_revote_naming_a_revotes_certificate() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let mut harness =
        node_before_the_boundary_certificate(0, &test_data, test_timeout_epoch_lock()).await;
    harness.apply(boundary.cert1_input()).await;
    let (cert1_12, _) = revote_certs(&harness, &test_data, view(12));
    harness
        .apply(ConsensusInput::Certificate1(ValidCert::new(
            cert1_12.clone(),
            epoch(1),
        )))
        .await;

    let leader = leader_index(&harness, view(13), epoch(1));
    let (_, leader_key) = BLSPubKey::generated_from_seed_indexed([0u8; 32], leader);
    let revote = ReVoteMessage::new(
        ReVote {
            view: view(13),
            epoch: epoch(1),
            cert1: cert1_12,
            timeout: None,
        },
        &test_signer(&leader_key),
    )
    .unwrap();
    harness.apply(ConsensusInput::ReVote(revote)).await;

    let vote = vote1_at(&harness, view(13)).expect("the node votes1 on the re-vote");
    assert_eq!(vote.vote.data, boundary.cert1.data);
}

/// A node owing a vote1 on a re-vote request at view 13 of a re-vote's
/// `Certificate1` at view 12, with the vote1 waiting for its action to be
/// stored.
async fn revote_vote1_waiting_on_storage(test_data: &TestData) -> ConsensusHarness {
    let boundary = &test_data.views[BOUNDARY];
    let mut harness =
        node_before_the_boundary_certificate(0, test_data, test_timeout_epoch_lock()).await;
    harness.defer_action(view(13), ActionKind::Vote);
    harness.apply(boundary.cert1_input()).await;
    let (cert1_12, _) = revote_certs(&harness, test_data, view(12));
    harness
        .apply(ConsensusInput::Certificate1(ValidCert::new(
            cert1_12.clone(),
            epoch(1),
        )))
        .await;
    let revote = revote_from_leader(
        &harness,
        ReVote {
            view: view(13),
            epoch: epoch(1),
            cert1: cert1_12,
            timeout: None,
        },
    );
    harness.apply(revote).await;
    assert!(
        vote1_at(&harness, view(13)).is_none(),
        "setup: the vote1 waits for its action to be stored"
    );
    harness
}

/// A vote1 on a re-vote request that waits for its action to be stored is not
/// sent once the node has timed the view out.
#[tokio::test]
async fn revote_vote1_waiting_on_storage_is_not_sent_after_a_timeout() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let mut harness = revote_vote1_waiting_on_storage(&test_data).await;
    harness.apply(ConsensusInput::Timeout(view(13))).await;
    harness.release_action(view(13), ActionKind::Vote).await;
    assert!(
        vote1_at(&harness, view(13)).is_none(),
        "no vote1 in a view timed out"
    );
}

/// A vote1 on a re-vote request that waits for its action to be stored is still
/// sent once a timeout certificate has moved the node past the view. The
/// specification permits it, but no longer owes it.
#[tokio::test]
async fn revote_vote1_waiting_on_storage_is_sent_after_leaving_the_view() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let mut harness = revote_vote1_waiting_on_storage(&test_data).await;
    let (cert1_12, _) = revote_certs(&harness, &test_data, view(12));
    let tc = timeout_cert(&harness, view(13), Some(cert1_12));
    harness.apply(timeout_cert_input(tc)).await;
    assert_eq!(
        *harness.consensus.current_view(),
        14,
        "setup: the node is past view 13"
    );
    harness.release_action(view(13), ActionKind::Vote).await;
    assert!(
        vote1_at(&harness, view(13)).is_some(),
        "the vote1 goes out once stored"
    );
}

/// A vote1 on a re-vote request that waits for its action to be stored is not
/// sent once a timeout certificate of the next epoch has moved the node there.
#[tokio::test]
async fn revote_vote1_waiting_on_storage_is_not_sent_after_an_epoch_change() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let mut harness = revote_vote1_waiting_on_storage(&test_data).await;
    let (cert1_12, _) = revote_certs(&harness, &test_data, view(12));
    let tc = timeout_cert_of(&harness, epoch(2), view(12), Some(cert1_12));
    harness.apply(timeout_cert_input(tc)).await;
    assert_eq!(
        harness.consensus.current_epoch(),
        epoch(2),
        "setup: the node is in epoch 2"
    );
    assert_eq!(
        *harness.consensus.current_view(),
        13,
        "setup: still in view 13"
    );
    harness.release_action(view(13), ActionKind::Vote).await;
    assert!(
        vote1_at(&harness, view(13)).is_none(),
        "no vote1 of an epoch the node has left"
    );
}

/// A node that decided the boundary block still votes2 on a re-vote's
/// `Certificate1` over it: the nodes that missed the first commit need the
/// re-vote's.
#[tokio::test]
async fn node_votes2_on_a_revote_of_a_block_it_decided() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let mut harness =
        node_before_the_boundary_certificate(0, &test_data, test_timeout_epoch_lock()).await;
    harness.apply(boundary.cert1_input()).await;
    harness.apply(boundary.cert2_input()).await;
    assert!(
        any(harness.outputs(), |o| decides_view(o, 10)),
        "setup: the node decides the boundary block"
    );

    let (cert1_12, _) = revote_certs(&harness, &test_data, view(12));
    harness
        .apply(ConsensusInput::Certificate1(ValidCert::new(
            cert1_12,
            epoch(1),
        )))
        .await;
    assert!(
        any(harness.outputs(), |o| is_vote2_for_view(o, 12)),
        "the node votes2 on the re-vote's certificate"
    );
}

/// A vote2 still waiting for its lock to be stored is not sent once the node
/// has moved to a later epoch: a node votes for no epoch earlier than its own.
#[tokio::test]
async fn pending_vote2_of_an_epoch_left_is_not_sent() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let mut harness =
        node_before_the_boundary_certificate(0, &test_data, test_timeout_epoch_lock()).await;
    let sent_vote2 = |outbox: &Outbox<ConsensusOutput<TestTypes>>| {
        outbox.iter().any(
            |o| matches!(o, ConsensusOutput::SendVote2(vote) if vote.view_number() == view(10)),
        )
    };

    // Applied directly, so nothing confirms the lock's storage and the vote2 waits.
    let mut outbox = Outbox::new();
    harness.consensus.apply(boundary.cert1_input(), &mut outbox);
    let lock = outbox
        .iter()
        .find_map(|o| match o {
            ConsensusOutput::PersistHighQc(qc) => Some(LockView::of(qc)),
            _ => None,
        })
        .expect("the node locks on the boundary block");
    assert!(!sent_vote2(&outbox));

    let tc = timeout_cert_of(&harness, epoch(2), view(11), Some(boundary.cert1.clone()));
    harness.consensus.apply(timeout_cert_input(tc), &mut outbox);
    assert_eq!(harness.consensus.current_epoch(), epoch(2));

    harness.consensus.apply(
        ConsensusInput::Stored(StorageOutput::HighQc(lock)),
        &mut outbox,
    );
    assert!(
        !sent_vote2(&outbox),
        "no vote2 of the epoch the node has left"
    );
}

/// A timeout certificate's lock whose payload is missing is asked for once per
/// view: a fetched proposal in the same view does not ask again, the next view
/// does.
#[tokio::test]
async fn lock_payload_is_requested_once_per_view() {
    let test_data = TestData::new_with_epoch_height(3, EPOCH_HEIGHT).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, EPOCH_HEIGHT, test_timeout_epoch_lock()).await;
    let locked = &test_data.views[0];
    let requests = |harness: &ConsensusHarness| payload_requests(harness, locked.view_number);

    // The block of the lock, without its payload.
    harness
        .apply_pair(locked.proposal_input_consensus(&node_key))
        .await;
    let lock = Some(locked.cert1.clone());
    harness
        .apply(timeout_cert_input(timeout_cert(
            &harness,
            view(1),
            lock.clone(),
        )))
        .await;
    assert_eq!(requests(&harness), 1, "the lock's payload is asked for");

    harness
        .apply(ConsensusInput::FetchedProposal(
            test_data.views[1].proposal_message(),
        ))
        .await;
    assert_eq!(requests(&harness), 1, "not again in the same view");

    harness
        .apply(timeout_cert_input(timeout_cert(&harness, view(2), lock)))
        .await;
    assert!(requests(&harness) > 1, "again in the next view");
}

/// The outgoing committee's re-vote and the incoming committee's first block
/// share the view after the boundary block, and a node votes1 on each: votes
/// are counted per epoch and view.
#[tokio::test]
async fn revote_and_first_block_share_a_view() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 2, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let first = &test_data.views[BOUNDARY + 1];
    let mut harness =
        node_before_the_boundary_certificate(0, &test_data, test_timeout_epoch_lock()).await;
    harness.apply(boundary.cert1_input()).await;

    let leader = leader_index(&harness, view(11), epoch(1));
    let (_, leader_key) = BLSPubKey::generated_from_seed_indexed([0u8; 32], leader);
    let revote = ReVoteMessage::new(
        ReVote {
            view: view(11),
            epoch: epoch(1),
            cert1: boundary.cert1.clone(),
            timeout: None,
        },
        &test_signer(&leader_key),
    )
    .unwrap();
    harness.apply(ConsensusInput::ReVote(revote)).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    harness
        .apply_pair(first.proposal_input_consensus(&node_key))
        .await;

    let epochs: Vec<EpochNumber> = harness
        .outputs()
        .iter()
        .filter_map(|o| match o {
            ConsensusOutput::SendVote1(vote) if vote.vote.view_number() == view(11) => {
                Some(vote.vote.data.epoch.expect("an epoch"))
            },
            _ => None,
        })
        .collect();
    assert_eq!(epochs, [epoch(1), epoch(2)]);
}

/// Under the certificate rule, after a timeout the parent is checked against
/// the lock the timeout certificate carries, not against the voter's own lock.
#[tokio::test]
async fn certificate_rule_checks_the_timeout_certificates_lock() {
    let test_data = TestData::new_with_epoch_height(6, EPOCH_HEIGHT).await;
    let harness =
        ConsensusHarness::new_with_upgrade_lock(0, EPOCH_HEIGHT, test_timeout_epoch_lock()).await;
    let parent = &test_data.views[3].cert1;

    let no_later = timeout_cert(&harness, view(6), Some(parent.clone()));
    assert!(
        certificate_rule_admits(parent, &no_later, epoch(1)),
        "a parent no earlier than the certificate's lock is admitted"
    );

    let later = timeout_cert(&harness, view(6), Some(test_data.views[4].cert1.clone()));
    assert!(
        !certificate_rule_admits(parent, &later, epoch(1)),
        "a parent earlier than the certificate's lock is refused"
    );
    assert!(
        !certificate_rule_admits(&test_data.views[4].cert1, &later, epoch(2)),
        "and so is any proposal of another epoch than the certificate's"
    );

    // A parent over the lock's block passes at any view: a re-vote certifies
    // the block again later, and the next epoch names the block's own cert.
    let mut revoted = test_data.views[4].cert1.clone();
    revoted.view_number = view(5);
    let revote_lock = timeout_cert(&harness, view(6), Some(revoted));
    assert!(certificate_rule_admits(
        &test_data.views[4].cert1,
        &revote_lock,
        epoch(1)
    ));
}

/// A node never votes2 at a view it sent a timeout vote for, across a restart
/// too: a node restarted after recording a timeout vote does not vote2 at that
/// view.
#[tokio::test]
async fn restarted_node_does_not_vote2_at_a_view_it_timed_out() {
    let test_data = TestData::new_with_epoch_height(3, EPOCH_HEIGHT).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, EPOCH_HEIGHT, test_timeout_epoch_lock()).await;
    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[0].block_reconstructed_input())
        .await;
    // The node timed view 1 out before it went down; its timeout action is
    // the last one recorded.
    harness.resume_from_restart(ViewNumber::genesis(), view(1), view(1));
    harness.apply(test_data.views[0].cert1_input()).await;
    assert_eq!(
        harness.consensus.lock_view().map(|lock| lock.view),
        Some(view(1))
    );
    assert!(
        !vote2_views(&harness).contains(&view(1)),
        "no vote2 at a view timed out before the restart"
    );
}

/// Rule 4: a node does not vote for an epoch earlier than its own, so a
/// re-vote of epoch 1 cannot take its vote1 in a view of epoch 2.
#[tokio::test]
async fn no_revote_once_in_the_next_epoch() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let mut harness =
        node_before_the_boundary_certificate(0, &test_data, test_timeout_epoch_lock()).await;
    harness.apply(boundary.cert1_input()).await;
    harness
        .apply(ConsensusInput::EpochChange(EpochChangeMessage::validated(
            boundary.cert1.clone(),
            boundary.cert2.clone(),
            boundary.proposal.data.clone(),
        )))
        .await;
    assert_eq!(harness.consensus.current_epoch(), epoch(2));

    let TimeoutEvidence::V3(timeout) =
        timeout_cert(&harness, view(13), Some(boundary.cert1.clone()))
    else {
        unreachable!()
    };
    let leader = leader_index(&harness, view(14), epoch(1));
    let (_, leader_key) = BLSPubKey::generated_from_seed_indexed([0u8; 32], leader);
    let revote = ReVoteMessage::new(
        ReVote {
            view: view(14),
            epoch: epoch(1),
            cert1: boundary.cert1.clone(),
            timeout: Some(timeout),
        },
        &test_signer(&leader_key),
    )
    .unwrap();
    harness.apply(ConsensusInput::ReVote(revote)).await;
    assert!(
        vote1_at(&harness, view(14)).is_none(),
        "a node of epoch 2 does not vote on a re-vote of epoch 1"
    );
}

/// The boundary block's `Certificate1` or `Certificate2` at a re-vote's `view`.
fn revote_certs(
    harness: &ConsensusHarness,
    test_data: &TestData,
    v: ViewNumber,
) -> (Certificate1<TestTypes>, Certificate2<TestTypes>) {
    let boundary = &test_data.views[BOUNDARY];
    let leaf = proposal_commitment(&boundary.proposal.data);
    let block = BlockHeader::<TestTypes>::block_number(&boundary.proposal.data.block_header);
    let membership = harness
        .membership_coordinator
        .membership_for_epoch(epoch(1))
        .unwrap();
    let (_, sk) = BLSPubKey::generated_from_seed_indexed([0u8; 32], 0);
    (
        build_cert1(leaf, epoch(1), block, &membership, v, &sk),
        build_cert2(leaf, epoch(1), block, &membership, v, &sk),
    )
}

/// A node at the start of epoch 2: the boundary block committed at its own
/// view, the epoch changed, and the first block of epoch 2 (view 11) proposed
/// and paired, with its payload.
async fn node_at_the_first_block(node_index: u64, test_data: &TestData) -> ConsensusHarness {
    let boundary = &test_data.views[BOUNDARY];
    let mut harness =
        node_before_the_boundary_certificate(node_index, test_data, test_timeout_epoch_lock())
            .await;
    harness.apply(boundary.cert1_input()).await;
    harness
        .apply(ConsensusInput::EpochChange(EpochChangeMessage::validated(
            boundary.cert1.clone(),
            boundary.cert2.clone(),
            boundary.proposal.data.clone(),
        )))
        .await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], node_index).0;
    let first = &test_data.views[BOUNDARY + 1];
    harness
        .apply_pair(first.proposal_input_consensus(&node_key))
        .await;
    harness.apply(first.block_reconstructed_input()).await;
    harness
}

/// A second first block of epoch 2, built on the boundary block's own
/// certificate at view 10 with a commit of it from a re-vote at view 20, is
/// malformed at view 21 without a timeout certificate.
///
/// Such a block would follow a re-vote by nodes of epoch 1 that never saw the
/// boundary block's first commit, and skip the committed first block. A
/// timeout certificate for the view before is what compares its parent with
/// the locks of the nodes that committed.
#[tokio::test]
async fn a_first_block_skipping_views_without_a_timeout_is_malformed() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 2, EPOCH_HEIGHT).await;
    let harness =
        ConsensusHarness::new_with_upgrade_lock(0, EPOCH_HEIGHT, test_timeout_epoch_lock()).await;
    let (_, cert2_20) = revote_certs(&harness, &test_data, view(20));
    let mut forked = test_data.views[BOUNDARY + 1].proposal.data.clone();
    forked.view_number = view(21);
    forked.next_epoch_justify_qc = Some(cert2_20);
    assert!(matches!(
        crate::proposal::well_formed(&forked, epoch_length(EPOCH_HEIGHT)),
        Err(crate::proposal::MalformedProposal::ViewChangeEvidenceMissing(v)) if v == view(21)
    ));
}

/// The outgoing epoch's re-vote certificate moves a node already in the next
/// epoch to the view after it, as it moves a node that takes it before the
/// epoch change. Otherwise the two would time out different views, and with
/// enough of each no timeout certificate would form.
#[tokio::test]
async fn earlier_epochs_revote_certificate_moves_a_node_in_the_next_epoch() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 2, EPOCH_HEIGHT).await;
    let mut harness = node_at_the_first_block(0, &test_data).await;
    assert_eq!(
        harness.consensus.current_epoch(),
        epoch(2),
        "setup: in epoch 2"
    );
    assert_eq!(
        harness.consensus.current_view(),
        view(11),
        "setup: in view 11"
    );
    let (revote_cert, _) = revote_certs(&harness, &test_data, view(11));
    harness
        .apply(ConsensusInput::Certificate1(ValidCert::new(
            revote_cert,
            epoch(1),
        )))
        .await;
    assert_eq!(harness.consensus.current_view(), view(12));
}

/// A certificate of the next epoch supersedes the outgoing epoch's re-vote
/// certificate at the same view, whichever arrives first.
#[tokio::test]
async fn later_epochs_certificate_supersedes_a_revotes_at_the_same_view() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 2, EPOCH_HEIGHT).await;
    let first = &test_data.views[BOUNDARY + 1];
    for revote_first in [true, false] {
        let mut harness = node_at_the_first_block(0, &test_data).await;
        let (mut revote_cert, _) = revote_certs(&harness, &test_data, view(11));
        revote_cert.view_number = view(11);
        let inputs = [
            ConsensusInput::Certificate1(ValidCert::new(revote_cert, epoch(1))),
            first.cert1_input(),
        ];
        let inputs = if revote_first {
            inputs
        } else {
            let [a, b] = inputs;
            [b, a]
        };
        for input in inputs {
            harness.apply(input).await;
        }
        assert_eq!(
            harness.consensus.cert1_at(view(11)),
            Some(&first.cert1),
            "the epoch 2 certificate is kept (re-vote first: {revote_first})"
        );
        assert_eq!(
            harness.consensus.lock_view().map(|lock| lock.view),
            Some(view(11))
        );
    }
}

/// Rule 4 for vote2: a node in epoch 2 does not vote2 on a re-vote of epoch 1.
#[tokio::test]
async fn no_vote2_on_a_revote_once_in_the_next_epoch() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 2, EPOCH_HEIGHT).await;
    let mut harness = node_at_the_first_block(0, &test_data).await;
    assert_eq!(harness.consensus.current_epoch(), epoch(2));
    let (cert1_20, _) = revote_certs(&harness, &test_data, view(20));
    harness
        .apply(ConsensusInput::Certificate1(ValidCert::new(
            cert1_20,
            epoch(1),
        )))
        .await;
    assert!(
        !vote2_views(&harness).contains(&view(20)),
        "no vote2 for an epoch earlier than the node's own"
    );
}

/// A node restarted with a lock of a later epoch than its decided anchor is in
/// its lock's epoch.
#[tokio::test]
async fn restored_lock_sets_the_epoch() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 2, EPOCH_HEIGHT).await;
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, EPOCH_HEIGHT, test_timeout_epoch_lock()).await;
    assert_eq!(harness.consensus.current_epoch(), epoch(1));
    harness
        .consensus
        .seed_locked_cert(test_data.views[BOUNDARY + 1].cert1.clone());
    assert_eq!(harness.consensus.current_epoch(), epoch(2));
}

/// The leader of the view after a re-vote's commit proposes the first block
/// of epoch 2 once that view times out, knowing the commit only from the
/// epoch change.
///
/// The first block names the boundary block's own certificate, and a commit
/// at a later view than that certificate skips views: only a timeout
/// certificate for the view before covers them.
#[tokio::test]
async fn first_block_after_a_revote_is_proposed() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let probe =
        ConsensusHarness::new_with_upgrade_lock(0, EPOCH_HEIGHT, test_timeout_epoch_lock()).await;
    let leader = leader_index(&probe, view(12), epoch(2));
    let mut harness =
        node_before_the_boundary_certificate(leader, &test_data, test_timeout_epoch_lock()).await;
    harness.apply(boundary.cert1_input()).await;
    let (_, cert2_11) = revote_certs(&harness, &test_data, view(11));
    harness
        .apply(ConsensusInput::EpochChange(EpochChangeMessage::validated(
            boundary.cert1.clone(),
            cert2_11.clone(),
            boundary.proposal.data.clone(),
        )))
        .await;
    assert!(
        !harness.outputs().iter().any(|o| matches!(
            o,
            ConsensusOutput::SendProposal(p) if p.data.view_number == view(12)
        )),
        "no first block in the view after the commit without a timeout"
    );

    let tc = timeout_cert_of(&harness, epoch(2), view(11), Some(boundary.cert1.clone()));
    harness.apply(timeout_cert_input(tc)).await;
    let proposal = harness
        .outputs()
        .iter()
        .find_map(|o| match o {
            ConsensusOutput::SendProposal(p) if p.data.view_number == view(12) => {
                Some(p.data.clone())
            },
            _ => None,
        })
        .expect("the leader proposes the first block of epoch 2");
    assert_eq!(proposal.epoch, epoch(2));
    assert_eq!(
        proposal.justify_qc, boundary.cert1,
        "it names the boundary block's own certificate"
    );
    assert_eq!(proposal.next_epoch_justify_qc, Some(cert2_11));
    assert!(proposal.view_change_evidence.is_some());
    assert!(crate::proposal::well_formed(&proposal, epoch_length(EPOCH_HEIGHT)).is_ok());
}

/// A fetch by a re-vote certificate's view is answered with the block it
/// certifies, which a node holding only the certificate cannot ask for by
/// its own view.
#[tokio::test]
async fn fetch_by_a_revote_view_returns_the_boundary_block() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let mut harness =
        node_before_the_boundary_certificate(0, &test_data, test_timeout_epoch_lock()).await;
    let (cert1_12, _) = revote_certs(&harness, &test_data, view(12));
    harness
        .apply(ConsensusInput::Certificate1(ValidCert::new(
            cert1_12,
            epoch(1),
        )))
        .await;
    let served = harness.consensus.signed_proposals_for_fetch(&view(12));
    assert_eq!(
        served.iter().map(|p| &p.data).collect::<Vec<_>>(),
        [&boundary.proposal.data],
        "the boundary block is served for the re-vote's view"
    );
    assert!(
        harness
            .consensus
            .signed_proposals_for_fetch(&view(13))
            .is_empty()
    );
}

/// A re-vote's commit at a view where the next epoch has a block of its own
/// does not keep that block from being decided.
#[tokio::test]
async fn revote_commit_at_a_view_does_not_hide_the_next_epochs_block_there() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 2, EPOCH_HEIGHT).await;
    let first = &test_data.views[BOUNDARY + 1];
    let mut harness = node_at_the_first_block(0, &test_data).await;
    // A late re-vote of epoch 1 commits the boundary block, already decided,
    // again at view 11, where the first block of epoch 2 is.
    let (_, cert2_11) = revote_certs(&harness, &test_data, view(11));
    harness
        .apply(ConsensusInput::Certificate2(ValidCert::new(
            cert2_11,
            epoch(1),
        )))
        .await;
    harness.apply(first.cert1_input()).await;
    harness.apply(first.cert2_input()).await;
    assert!(
        harness.outputs().iter().any(|o| matches!(
            o,
            ConsensusOutput::LeafDecided { leaves, .. }
                if leaves.first().is_some_and(|l| l.view_number() == view(11))
        )),
        "the first block of epoch 2 is decided"
    );
}

/// A node holding the boundary block and a re-vote's `Certificate2` over it,
/// but neither `Certificate1`, decides the block once its own `Certificate1`
/// arrives, and sends the epoch change.
#[tokio::test]
async fn own_certificate1_after_a_revotes_certificate2_decides_the_boundary_block() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let mut harness =
        node_before_the_boundary_certificate(0, &test_data, test_timeout_epoch_lock()).await;
    let decided_boundary = |harness: &ConsensusHarness| {
        harness.outputs().iter().any(|o| {
            matches!(
                o,
                ConsensusOutput::LeafDecided { leaves, .. }
                    if leaves.first().is_some_and(|l| l.view_number() == view(10))
            )
        })
    };

    let (_, cert2_12) = revote_certs(&harness, &test_data, view(12));
    harness
        .apply(ConsensusInput::Certificate2(ValidCert::new(
            cert2_12,
            epoch(1),
        )))
        .await;
    assert!(!decided_boundary(&harness), "no Certificate1 is held yet");

    harness.apply(boundary.cert1_input()).await;
    assert!(decided_boundary(&harness), "the boundary block is decided");
    assert!(
        harness
            .outputs()
            .iter()
            .any(|o| matches!(o, ConsensusOutput::SendEpochChange(_))),
        "the epoch change is sent"
    );
}

/// A node that missed the boundary block's `Certificate1` and the re-vote's
/// decides the block when the first block of the next epoch arrives, naming
/// the block's own certificate and carrying the re-vote's `Certificate2`.
#[tokio::test]
async fn first_block_carrying_a_revotes_commit_decides_the_boundary_block() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 2, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let first = &test_data.views[BOUNDARY + 1];
    let mut harness =
        node_before_the_boundary_certificate(0, &test_data, test_timeout_epoch_lock()).await;

    // The first block of epoch 2 at view 12, after a re-vote at view 11.
    let (_, cert2_11) = revote_certs(&harness, &test_data, view(11));
    let tc = timeout_cert_of(&harness, epoch(2), view(11), Some(boundary.cert1.clone()));
    let mut proposal = first.proposal_message();
    proposal.proposal.data.view_number = view(12);
    proposal.proposal.data.next_epoch_justify_qc = Some(cert2_11);
    proposal.proposal.data.view_change_evidence = Some(tc);
    assert_eq!(proposal.proposal.data.justify_qc, boundary.cert1);
    assert!(
        crate::proposal::well_formed(&proposal.proposal.data, epoch_length(EPOCH_HEIGHT)).is_ok()
    );
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let mut share = first.vid_share_for(&node_key);
    share.view_number = view(12);
    let leader = leader_index(&harness, view(12), epoch(2));
    let leader_key = BLSPubKey::generated_from_seed_indexed([0u8; 32], leader).0;
    harness
        .apply_pair((
            ConsensusInput::Proposal(leader_key, proposal),
            ConsensusInput::VidShare(share),
        ))
        .await;

    assert!(
        harness.outputs().iter().any(|o| matches!(
            o,
            ConsensusOutput::LeafDecided { leaves, .. }
                if leaves.first().is_some_and(|l| l.view_number() == view(10))
        )),
        "the boundary block is decided"
    );
}

/// A node that decided the boundary block by a re-vote's certificates alone
/// lacks the block's own `Certificate1`, which the next epoch's first block
/// names, and no longer fetches it. A peer's epoch change brings it: every
/// node that announced the certificate sends one as it decides the block.
#[tokio::test]
async fn epoch_change_brings_the_own_certificate1_to_a_node_decided_by_a_revote() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let probe =
        ConsensusHarness::new_with_upgrade_lock(0, EPOCH_HEIGHT, test_timeout_epoch_lock()).await;
    let leader = leader_index(&probe, view(14), epoch(2));
    let mut harness = node_decided_by_a_revote_alone(leader, &test_data).await;
    let (cert1_12, cert2_12) = revote_certs(&harness, &test_data, view(12));
    let first_block = |harness: &ConsensusHarness| {
        harness.outputs().iter().find_map(|o| match o {
            ConsensusOutput::SendProposal(p) if p.data.view_number == view(14) => {
                Some(p.data.clone())
            },
            _ => None,
        })
    };

    // The first view of epoch 2 times out, and this node leads the next.
    let tc = timeout_cert_of(&harness, epoch(2), view(13), Some(cert1_12));
    harness.apply(timeout_cert_input(tc)).await;
    assert!(
        first_block(&harness).is_none(),
        "setup: no first block without the certificate it names"
    );

    harness
        .apply(ConsensusInput::EpochChange(EpochChangeMessage::validated(
            boundary.cert1.clone(),
            cert2_12.clone(),
            boundary.proposal.data.clone(),
        )))
        .await;

    assert_eq!(persisted_boundary_certs(&harness), [&boundary.cert1]);
    let proposal = first_block(&harness).expect("the leader proposes the first block of epoch 2");
    assert_eq!(proposal.justify_qc, boundary.cert1);
    assert_eq!(proposal.next_epoch_justify_qc, Some(cert2_12));
    assert!(crate::proposal::well_formed(&proposal, epoch_length(EPOCH_HEIGHT)).is_ok());
}

/// So does the first block of the next epoch, which names the certificate as
/// its parent's, should no epoch change reach the node.
#[tokio::test]
async fn first_block_brings_the_own_certificate1_to_a_node_decided_by_a_revote() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 2, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let first = &test_data.views[BOUNDARY + 1];
    let mut harness = node_decided_by_a_revote_alone(0, &test_data).await;
    let (cert1_12, cert2_12) = revote_certs(&harness, &test_data, view(12));

    // The first block of epoch 2 at view 14, after view 13 timed out.
    let tc = timeout_cert_of(&harness, epoch(2), view(13), Some(cert1_12));
    let mut proposal = first.proposal_message();
    proposal.proposal.data.view_number = view(14);
    proposal.proposal.data.next_epoch_justify_qc = Some(cert2_12);
    proposal.proposal.data.view_change_evidence = Some(tc);
    assert_eq!(proposal.proposal.data.justify_qc, boundary.cert1);
    assert!(
        crate::proposal::well_formed(&proposal.proposal.data, epoch_length(EPOCH_HEIGHT)).is_ok()
    );
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let mut share = first.vid_share_for(&node_key);
    share.view_number = view(14);
    let leader = leader_index(&harness, view(14), epoch(2));
    let leader_key = BLSPubKey::generated_from_seed_indexed([0u8; 32], leader).0;
    harness
        .apply_pair((
            ConsensusInput::Proposal(leader_key, proposal),
            ConsensusInput::VidShare(share),
        ))
        .await;

    assert_eq!(persisted_boundary_certs(&harness), [&boundary.cert1]);
    assert_eq!(harness.consensus.current_epoch(), epoch(2));
}

/// A node that decided the boundary block by a re-vote's certificates at view
/// 12, having missed every message that carries the block's own
/// `Certificate1`.
async fn node_decided_by_a_revote_alone(node_index: u64, test_data: &TestData) -> ConsensusHarness {
    let mut harness =
        node_before_the_boundary_certificate(node_index, test_data, test_timeout_epoch_lock())
            .await;
    let (cert1_12, cert2_12) = revote_certs(&harness, test_data, view(12));
    harness
        .apply(ConsensusInput::Certificate1(ValidCert::new(
            cert1_12,
            epoch(1),
        )))
        .await;
    harness
        .apply(ConsensusInput::Certificate2(ValidCert::new(
            cert2_12,
            epoch(1),
        )))
        .await;
    assert!(
        any(harness.outputs(), |o| decides_view(o, 10)),
        "setup: the re-vote's certificates decide the block"
    );
    assert!(
        harness.consensus.cert1_in(view(10), epoch(1)).is_none()
            && persisted_boundary_certs(&harness).is_empty(),
        "setup: without the block's own certificate"
    );
    assert!(
        !harness.consensus.wants_cert1(view(10), epoch(1)),
        "setup: which a hint no longer makes the node fetch"
    );
    harness
}

/// The boundary certificates the node asked storage to persist.
fn persisted_boundary_certs(harness: &ConsensusHarness) -> Vec<&Certificate1<TestTypes>> {
    harness
        .outputs()
        .iter()
        .filter_map(|o| match o {
            ConsensusOutput::PersistBoundaryQc(cert1) => Some(cert1),
            _ => None,
        })
        .collect()
}

/// A node lacking both the re-vote's block and its payload fetches both.
#[tokio::test]
async fn revote_fetches_the_block_and_then_its_payload() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let mut harness = node_without_the_boundary_block(&test_data).await;
    // A re-vote on the block arrives.
    let TimeoutEvidence::V3(timeout) =
        timeout_cert(&harness, view(11), Some(boundary.cert1.clone()))
    else {
        unreachable!()
    };
    let leader = leader_index(&harness, view(12), epoch(1));
    let (_, leader_key) = BLSPubKey::generated_from_seed_indexed([0u8; 32], leader);
    let revote = ReVoteMessage::new(
        ReVote {
            view: view(12),
            epoch: epoch(1),
            cert1: boundary.cert1.clone(),
            timeout: Some(timeout),
        },
        &test_signer(&leader_key),
    )
    .unwrap();
    harness.apply(ConsensusInput::ReVote(revote)).await;
    let requested_block = harness.outputs().iter().any(
        |o| matches!(o, ConsensusOutput::RequestMissingProposal { view: v, .. } if *v == view(10)),
    );
    assert!(requested_block, "the node fetches the block");

    harness
        .apply(ConsensusInput::FetchedProposal(boundary.proposal_message()))
        .await;
    assert!(
        payload_requests(&harness, view(10)) > 0,
        "and then its payload"
    );

    harness.apply(boundary.block_reconstructed_input()).await;
    assert!(
        vote1_at(&harness, view(12)).is_some(),
        "and votes once it has both"
    );
}

/// A re-vote's certificate is grounds for the view after it, as any `Cert1`
/// is, even to a node without the block.
///
/// A re-vote asked in the view right after the block carries no timeout
/// certificate, so only its certificate can move the node. Left behind, the
/// node would time out a view the rest of the committee has left.
#[tokio::test]
async fn revote_certificate_moves_a_node_without_the_block() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let mut harness = node_without_the_boundary_block(&test_data).await;
    let leader = leader_index(&harness, view(11), epoch(1));
    let (_, leader_key) = BLSPubKey::generated_from_seed_indexed([0u8; 32], leader);
    let revote = ReVoteMessage::new(
        ReVote {
            view: view(11),
            epoch: epoch(1),
            cert1: boundary.cert1.clone(),
            timeout: None,
        },
        &test_signer(&leader_key),
    )
    .unwrap();
    harness.apply(ConsensusInput::ReVote(revote)).await;
    assert_eq!(harness.consensus.current_view(), view(11));

    harness.apply(ConsensusInput::Timeout(view(10))).await;
    assert!(
        last_timeout_vote(&harness).is_none_or(|vote| vote.view_number() != view(10)),
        "the node does not time out the view it has left"
    );
}

/// A node, run under the certificate rule, through views 1..=9 of epoch 1, that
/// never saw the boundary block at view 10.
async fn node_without_the_boundary_block(test_data: &TestData) -> ConsensusHarness {
    // Not the leader of view 10, which would hold the payload it built.
    const NODE: u64 = 5;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], NODE).0;
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(NODE, EPOCH_HEIGHT, test_timeout_epoch_lock())
            .await;
    for v in &test_data.views[..BOUNDARY] {
        harness
            .apply_pair(v.proposal_input_consensus(&node_key))
            .await;
        harness.apply(v.block_reconstructed_input()).await;
        harness.apply(v.cert1_input()).await;
        harness.apply(v.cert2_input()).await;
    }
    harness
}

/// The leader of the view after a re-vote's commit does not propose the first
/// block of epoch 2 on a timeout certificate of epoch 1, which voters of
/// epoch 2 would refuse, nor without one, which would skip views.
#[tokio::test]
async fn first_block_after_a_revote_drops_a_timeout_certificate_of_the_old_epoch() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let probe =
        ConsensusHarness::new_with_upgrade_lock(0, EPOCH_HEIGHT, test_timeout_epoch_lock()).await;
    let leader = leader_index(&probe, view(13), epoch(2));
    // The leader lacks the boundary block's payload, so on the timeout
    // certificate it can neither re-vote nor build on its earlier lock, which
    // the certificate's lock refuses: it has not acted in view 13 when the
    // commit arrives.
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], leader).0;
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(leader, EPOCH_HEIGHT, test_timeout_epoch_lock())
            .await;
    for v in &test_data.views[..BOUNDARY] {
        harness
            .apply_pair(v.proposal_input_consensus(&node_key))
            .await;
        harness.apply(v.block_reconstructed_input()).await;
        harness.apply(v.cert1_input()).await;
        harness.apply(v.cert2_input()).await;
    }
    harness
        .apply_pair(boundary.proposal_input_consensus(&node_key))
        .await;
    harness.apply(boundary.cert1_input()).await;
    harness
        .apply(timeout_cert_input(timeout_cert(
            &harness,
            view(12),
            Some(boundary.cert1.clone()),
        )))
        .await;
    assert!(
        !harness.outputs().iter().any(|o| match o {
            ConsensusOutput::SendReVote(r) => r.revote.view == view(13),
            ConsensusOutput::SendProposal(p) => p.data.view_number == view(13),
            _ => false,
        }),
        "setup: the leader has not acted in view 13"
    );
    let (_, cert2_12) = revote_certs(&harness, &test_data, view(12));
    harness
        .apply(ConsensusInput::EpochChange(EpochChangeMessage::validated(
            boundary.cert1.clone(),
            cert2_12.clone(),
            boundary.proposal.data.clone(),
        )))
        .await;
    assert!(
        !harness.outputs().iter().any(|o| matches!(
            o,
            ConsensusOutput::SendProposal(p) if p.data.view_number == view(13)
        )),
        "the leader does not propose in view 13"
    );
}

/// After a timeout, a node locked in epoch 2 still votes for a first block on
/// the boundary block whose timeout certificate admits it: the certificate's
/// lock, not the voter's own, decides there. A lock released to the node
/// late cannot then make it refuse honest proposals.
#[tokio::test]
async fn late_lock_of_the_next_epoch_does_not_refuse_an_admitted_first_block() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 2, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let first = &test_data.views[BOUNDARY + 1];
    let mut harness = node_at_the_first_block(0, &test_data).await;
    harness.apply(first.cert1_input()).await;
    assert_eq!(
        harness.consensus.lock_view().map(|lock| lock.view),
        Some(view(11))
    );

    // View 11 timed out under epoch 2 with the boundary block as the lock.
    let membership = harness
        .membership_coordinator
        .membership_for_epoch(epoch(2))
        .unwrap();
    let tc = TimeoutEvidence::V3(build_timeout_cert3_with_lock(
        view(11),
        epoch(2),
        Some(boundary.cert1.clone()),
        &membership,
    ));
    let mut again = first.proposal.clone();
    again.data.view_number = view(12);
    again.data.view_change_evidence = Some(tc.clone());
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let mut share = first.vid_share_for(&node_key);
    share.view_number = view(12);
    harness
        .apply(ConsensusInput::TimeoutCertificate(ValidCert::new(
            tc,
            epoch(2),
        )))
        .await;
    harness
        .apply_pair((
            ConsensusInput::Proposal(first.leader_public_key, ProposalMessage::validated(again)),
            ConsensusInput::VidShare(share),
        ))
        .await;
    assert!(
        vote1_at(&harness, view(12)).is_some(),
        "the timeout certificate's lock admits the boundary block"
    );
}

/// Whether the node asked for the proposal of `leaf_commit` to be fetched.
fn fetches(harness: &ConsensusHarness, leaf_commit: Commitment<Leaf2<TestTypes>>) -> bool {
    any(
        harness.outputs(),
        |o| matches!(o, ConsensusOutput::RequestMissingProposal { leaf_commit: c, .. } if *c == leaf_commit),
    )
}

/// A boundary block held without this node's share is adopted on a re-vote's
/// `Certificate2`, which names it at a later view, rather than fetched again.
#[tokio::test]
async fn parked_boundary_block_is_adopted_on_a_later_revote_certificate2() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let leaf = proposal_commitment(&boundary.proposal.data);
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let mut harness =
        node_before_the_boundary_block(0, &test_data, test_timeout_epoch_lock()).await;
    let (proposal, _share) = boundary.proposal_input_consensus(&node_key);
    harness.apply(proposal).await;
    assert!(
        !any(harness.outputs(), is_proposal_certified),
        "setup: the block is parked, waiting for the node's share"
    );

    let (_, cert2_12) = revote_certs(&harness, &test_data, view(12));
    harness
        .apply(ConsensusInput::Certificate2(ValidCert::new(
            cert2_12,
            epoch(1),
        )))
        .await;
    assert!(
        any(harness.outputs(), is_proposal_certified),
        "the parked block is adopted on the re-vote's commit"
    );
    assert!(!fetches(&harness, leaf), "and not fetched again");
}

/// The same, in the other order: a parked boundary block arriving after a
/// re-vote's `Certificate2` is adopted on it.
#[tokio::test]
async fn boundary_block_parked_after_a_revote_certificate2_is_adopted() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let mut harness =
        node_before_the_boundary_block(0, &test_data, test_timeout_epoch_lock()).await;
    let (_, cert2_12) = revote_certs(&harness, &test_data, view(12));
    harness
        .apply(ConsensusInput::Certificate2(ValidCert::new(
            cert2_12,
            epoch(1),
        )))
        .await;

    let (proposal, _share) = boundary.proposal_input_consensus(&node_key);
    harness.apply(proposal).await;
    assert!(
        any(harness.outputs(), is_proposal_certified),
        "the block is adopted on the re-vote's commit already held"
    );
}

/// A node that decides the boundary block only through the first block of the
/// next epoch reports the `Certificate2` that block carries for it: no leaf
/// holds it, and nothing else on the node proves epoch 1.
#[tokio::test]
async fn boundary_block_decided_as_an_ancestor_comes_with_its_certificate2() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 2, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let first = &test_data.views[BOUNDARY + 1];
    let mut harness = node_restarted_before_the_boundary(
        &test_data,
        [boundary.proposal.data.clone(), first.proposal.data.clone()],
    )
    .await;
    harness.apply(first.cert1_input()).await;
    harness.apply(first.cert2_input()).await;
    assert_eq!(
        last_decide(&harness),
        (vec![view(11), view(10)], vec![boundary.cert2.clone()])
    );
}

/// The same when the first block of the next epoch was restored from storage,
/// which does not keep the certificate, and the node received the certificate
/// of a re-vote without the `Certificate1` it needs to decide by it.
#[tokio::test]
async fn boundary_block_decided_as_an_ancestor_comes_with_a_held_certificate2() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 2, EPOCH_HEIGHT).await;
    let first = &test_data.views[BOUNDARY + 1];
    let mut restored = first.proposal.data.clone();
    restored.next_epoch_justify_qc = None;
    let mut harness = node_restarted_before_the_boundary(
        &test_data,
        [test_data.views[BOUNDARY].proposal.data.clone(), restored],
    )
    .await;
    let (_, cert2_12) = revote_certs(&harness, &test_data, view(12));
    harness
        .apply(ConsensusInput::Certificate2(ValidCert::new(
            cert2_12.clone(),
            epoch(1),
        )))
        .await;
    assert!(
        !any(harness.outputs(), |o| decides_view(o, 10)),
        "setup: no decide without a Certificate1"
    );

    harness.apply(first.cert1_input()).await;
    harness.apply(first.cert2_input()).await;
    assert_eq!(
        last_decide(&harness),
        (vec![view(11), view(10)], vec![cert2_12])
    );
}

/// A node restarted with the block before the boundary block as its decided
/// anchor, holding `undecided`.
async fn node_restarted_before_the_boundary(
    test_data: &TestData,
    undecided: [Proposal<TestTypes>; 2],
) -> ConsensusHarness {
    let anchor = &test_data.views[BOUNDARY - 1];
    ConsensusHarness::restarted_from(
        0,
        anchor.proposal.data.clone(),
        anchor.cert1.clone(),
        undecided,
    )
    .await
}

/// The views of the last decide's leaves, and its boundary certificates.
fn last_decide(harness: &ConsensusHarness) -> (Vec<ViewNumber>, Vec<Certificate2<TestTypes>>) {
    harness
        .outputs()
        .iter()
        .filter_map(|o| match o {
            ConsensusOutput::LeafDecided {
                leaves,
                boundary_cert2s,
                ..
            } => Some((
                leaves.iter().map(|leaf| leaf.view_number()).collect(),
                boundary_cert2s.clone(),
            )),
            _ => None,
        })
        .last()
        .expect("a decide")
}
