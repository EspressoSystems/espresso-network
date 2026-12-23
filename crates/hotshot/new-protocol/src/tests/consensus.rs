use std::{marker::PhantomData, sync::Arc};

use committable::{Commitment, CommitmentBoundsArkless, Committable};
use hotshot_example_types::{
    block_types::TestBlockHeader,
    node_types::{TEST_VERSIONS, TestTypes},
    state_types::TestValidatedState,
};
use hotshot_types::{
    data::{EpochNumber, Leaf2, VidCommitment, VidCommitment2, ViewNumber},
    message::Proposal as SignedProposal,
    signature_key::BLSPubKey,
    simple_certificate::{LightClientStateUpdateCertificateV2, TimeoutEvidence},
    simple_vote::{HasEpoch, LockView, QuorumData2, SimpleVote, TimeoutData2, Vote2Data},
    traits::{
        ValidatedState,
        block_contents::BlockHeader,
        signature_key::{SchemeId, SignatureKey},
    },
    vote::HasViewNumber,
};

use super::common::{
    coordinator_builder::{build_genesis_cert1, build_genesis_proposal},
    utils::{
        TestData, TestView, build_cert1, build_cert2, build_state_cert_for_test,
        build_timeout_cert2_signed_by, build_timeout_cert3, build_timeout_cert3_with_lock,
        epoch_length, mock_membership,
    },
};
use crate::{
    cert_verifier::ValidCert,
    consensus::{CertificateRelay, ConsensusInput, ConsensusOutput, recorded::HeldKind},
    coordinator::GcScope,
    helpers::{proposal_commitment, test_timeout_epoch_lock, test_upgrade_lock},
    leader_trace::LeaderEvent,
    message::{
        Certificate1, Proposal, ProposalMessage, TimeoutBallot, TimeoutVote,
        certificate::{CertificateId, CertificateKind},
    },
    outbox::Outbox,
    proposal::{ProposalValidator, ValidationError},
    state::StateResponse,
    storage::{ActionKind, StorageOutput},
    tests::common::{
        assertions::{
            any, count_matching, decides_view, is_leaf_decided, is_persist_proposal, is_proposal,
            is_proposal_certified, is_proposal_for_view, is_proposal_paired, is_record_action,
            is_request_block_and_header, is_request_state, is_send_cert1, is_send_cert2,
            is_send_certificate_hint, is_send_timeout_cert, is_send_timeout_vote, is_view_changed,
            is_vote1, is_vote1_for_view, is_vote2, is_vote2_for_view, node_index_for_key,
        },
        signing::test_signer,
        utils::{
            ConsensusHarness, MockBlock, RecordingTracer, payload_requests, state_verified_input,
            timeout_cert_input, timeout_cert_of,
        },
    },
};

/// Fresh consensus with no locked_cert accepts any proposal (genesis safety).
#[tokio::test]
async fn test_safety_genesis_no_lock() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(2).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;

    assert!(
        any(harness.outputs(), is_request_state),
        "Proposal should be accepted with no locked cert"
    );
}

/// A timeout vote names the node's own epoch, whatever prompted it.
///
/// A one-honest indication carries the epoch the remote f+1 stake voted
/// under, which at a boundary is not this node's. Signing that would attest,
/// as a member of a committee the node may have left, that it gave up on the
/// view. Once the timeout epoch version is in effect the signature covers the
/// epoch, so the attestation is real; see
/// `test_timeout_vote_binds_the_local_epoch_when_upgraded`.
#[tokio::test]
async fn test_timeout_vote_names_the_local_epoch() {
    let mut harness = ConsensusHarness::new(0).await;
    let view = ViewNumber::new(2);
    let local = EpochNumber::genesis() + 1;
    harness.set_view(view, local);

    // Whichever input prompts it, and however many times.
    harness.apply(ConsensusInput::Timeout(view)).await;
    harness.apply(ConsensusInput::TimeoutOneHonest(view)).await;

    let epochs: Vec<_> = harness
        .outputs()
        .iter()
        .filter_map(|o| match o {
            ConsensusOutput::SendTimeoutVote(vote, ..) => Some(HasEpoch::epoch(vote)),
            _ => None,
        })
        .collect();
    assert_eq!(epochs, vec![Some(local), Some(local)]);
}

/// Once the timeout epoch version is in effect the vote is cast in the form
/// whose signature covers the epoch, and the epoch it covers is the local one.
#[tokio::test]
async fn test_timeout_vote_binds_the_local_epoch_when_upgraded() {
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, 10, test_timeout_epoch_lock()).await;
    let view = ViewNumber::new(2);
    let local = EpochNumber::genesis() + 1;
    harness.set_view(view, local);

    harness.apply(ConsensusInput::Timeout(view)).await;

    let votes: Vec<_> = harness
        .outputs()
        .iter()
        .filter_map(|o| match o {
            ConsensusOutput::SendTimeoutVote(vote, ..) => Some(vote.clone()),
            _ => None,
        })
        .collect();
    let [TimeoutVote::V3(vote)] = votes.as_slice() else {
        panic!("expected one epoch binding timeout vote, got {votes:?}");
    };
    assert_eq!(vote.vote().data.view, view);
    assert_eq!(vote.vote().data.epoch, local);
}

/// A timeout vote waiting for its action to be stored is not replaced by one
/// the node signs for the same view in a later epoch. Each answers its own timer,
/// and both are sent once the action is stored.
#[tokio::test]
async fn test_timeout_votes_waiting_on_storage_are_kept_per_epoch() {
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, 10, test_timeout_epoch_lock()).await;
    let view = ViewNumber::new(2);
    let first = EpochNumber::genesis();
    harness.defer_action(view, ActionKind::Timeout);
    harness.set_view(view, first);
    harness.apply(ConsensusInput::Timeout(view)).await;
    harness.set_view(view, first + 1);
    harness.apply(ConsensusInput::TimeoutOneHonest(view)).await;
    assert!(
        !any(harness.outputs(), is_send_timeout_vote),
        "setup: both votes wait for the action to be stored"
    );

    harness.release_action(view, ActionKind::Timeout).await;
    let epochs: Vec<_> = harness
        .outputs()
        .iter()
        .filter_map(|o| match o {
            ConsensusOutput::SendTimeoutVote(vote, ..) => Some(HasEpoch::epoch(vote)),
            _ => None,
        })
        .collect();
    assert_eq!(epochs, vec![Some(first), Some(first + 1)]);
}

/// A timeout certificate from an epoch the node has left does not pull it back.
///
/// The certificate names the epoch its voters signed under, and at a boundary
/// the two sides certify the same view under different epochs. Only the first
/// certificate for a view is kept, so adopting the earlier epoch here would
/// strand the node there: the later one is dropped as a duplicate, and the
/// node's next timeout vote joins the side it had already left.
#[tokio::test]
async fn test_timeout_certificate_does_not_lower_the_epoch() {
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, 10, test_timeout_epoch_lock()).await;
    let test_data = TestData::new(2).await;
    let timed_out = &test_data.views[1];
    let left = timed_out.epoch_number;
    let entered = left + 1;
    harness.set_view(timed_out.view_number, entered);
    let membership = harness
        .membership_coordinator
        .membership_for_epoch(left)
        .expect("the epoch resolves");

    harness
        .apply(ConsensusInput::TimeoutCertificate(ValidCert::new(
            build_timeout_cert3(
                timed_out.view_number,
                left,
                &membership,
                &timed_out.leader_public_key,
                &timed_out.leader_private_key,
            ),
            left,
        )))
        .await;

    assert_eq!(harness.consensus.current_epoch(), entered);
    let changes: Vec<_> = harness
        .outputs()
        .iter()
        .filter_map(|o| match o {
            ConsensusOutput::ViewChanged(view, epoch) => Some((*view, *epoch)),
            _ => None,
        })
        .collect();
    assert_eq!(changes, vec![(timed_out.view_number + 1, entered)]);
}

/// A timeout certificate that does not bind its epoch leaves the epoch alone.
///
/// Nothing signed that field, so the sender chose it, and a node carried past
/// the network stops admitting the votes and certificates that would correct
/// it. The view still advances: that is what the certificate attests to.
#[tokio::test]
async fn test_unbound_timeout_certificate_does_not_move_the_epoch() {
    // Tests behaviour before 0.7.
    crate::helpers::pin_test_version(versions::NEW_PROTOCOL_VERSION);
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(2).await;
    let timed_out = &test_data.views[1];
    let here = timed_out.epoch_number;
    harness.set_view(timed_out.view_number, here);

    harness
        .apply(ConsensusInput::TimeoutCertificate(ValidCert::new(
            timed_out.timeout_cert.clone(),
            here + 2,
        )))
        .await;

    assert_eq!(harness.consensus.current_epoch(), here);
    assert_eq!(
        *harness.consensus.current_view(),
        *timed_out.view_number + 1
    );
    let changes: Vec<_> = harness
        .outputs()
        .iter()
        .filter_map(|o| match o {
            ConsensusOutput::ViewChanged(view, epoch) => Some((*view, *epoch)),
            _ => None,
        })
        .collect();
    assert_eq!(changes, vec![(timed_out.view_number + 1, here)]);
}

/// A timeout certificate from a later epoch carries the node forward.
///
/// A node that missed the boundary is in the epoch the network has left, and
/// during a run of timeouts the certificate is the only thing telling it so.
/// Once the epoch is bound, a supermajority of that epoch's committee signed
/// the statement, so it is worth taking.
#[tokio::test]
async fn test_timeout_certificate_raises_the_epoch() {
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, 10, test_timeout_epoch_lock()).await;
    let test_data = TestData::new(2).await;
    let timed_out = &test_data.views[1];
    let behind = timed_out.epoch_number;
    let ahead = behind + 1;
    harness.set_view(timed_out.view_number, behind);
    harness
        .membership_coordinator
        .membership()
        .register_epoch(ahead, [0u8; 32]);
    let membership = harness
        .membership_coordinator
        .membership_for_epoch(ahead)
        .expect("the epoch resolves");

    harness
        .apply(ConsensusInput::TimeoutCertificate(ValidCert::new(
            build_timeout_cert3(
                timed_out.view_number,
                ahead,
                &membership,
                &timed_out.leader_public_key,
                &timed_out.leader_private_key,
            ),
            ahead,
        )))
        .await;

    assert_eq!(harness.consensus.current_epoch(), ahead);
    let changes: Vec<_> = harness
        .outputs()
        .iter()
        .filter_map(|o| match o {
            ConsensusOutput::ViewChanged(view, epoch) => Some((*view, *epoch)),
            _ => None,
        })
        .collect();
    assert_eq!(changes, vec![(timed_out.view_number + 1, ahead)]);
}

/// A second timeout certificate for a view we have already certified is kept
/// for its epoch, when that epoch is bound and later than the one we hold.
///
/// Its signers attested to being in that epoch, so the node is at least that
/// far along even though it never saw the boundary. It replaces the stored
/// certificate, which is what we would propose with and what a peer catching
/// up would be answered with, and the view does not change again.
#[tokio::test]
async fn test_later_timeout_certificate_is_kept_for_its_epoch() {
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, 10, test_timeout_epoch_lock()).await;
    let test_data = TestData::new(2).await;
    let timed_out = &test_data.views[1];
    let behind = timed_out.epoch_number;
    let ahead = behind + 1;
    harness.set_view(timed_out.view_number, behind);
    harness
        .membership_coordinator
        .membership()
        .register_epoch(ahead, [0u8; 32]);

    let membership = harness.membership_coordinator.clone();
    let certificate = |epoch| {
        let membership = membership
            .membership_for_epoch(epoch)
            .expect("the epoch resolves");
        ConsensusInput::TimeoutCertificate(ValidCert::new(
            build_timeout_cert3(
                timed_out.view_number,
                epoch,
                &membership,
                &timed_out.leader_public_key,
                &timed_out.leader_private_key,
            ),
            epoch,
        ))
    };

    harness.apply(certificate(behind)).await;
    assert_eq!(harness.consensus.current_epoch(), behind);

    harness.apply(certificate(ahead)).await;

    assert_eq!(harness.consensus.current_epoch(), ahead);
    let entered = timed_out.view_number + 1;
    assert_eq!(
        harness
            .consensus
            .timeout_cert_at(entered)
            .and_then(HasEpoch::epoch),
        Some(ahead),
        "the later certificate replaces the one we hold"
    );
    assert_eq!(
        count_matching(harness.outputs(), is_view_changed),
        1,
        "the view is already where the second certificate would put it"
    );
}

/// A node at 0.7 holding view 1's block, its payload and its `Certificate2`,
/// but not its `Certificate1`, so it cannot decide it yet.
async fn node_with_certificate2_only(test_data: &TestData) -> ConsensusHarness {
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, 10, test_timeout_epoch_lock()).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let block = &test_data.views[0];
    harness
        .apply_pair(block.proposal_input_consensus(&node_key))
        .await;
    harness.apply(block.block_reconstructed_input()).await;
    harness.apply(block.cert2_input()).await;
    assert!(
        !any(harness.outputs(), |o| decides_view(o, 1)),
        "setup: no decide without the Certificate1"
    );
    harness
}

/// A second timeout certificate for a view the node has entered still has its
/// lock kept.
///
/// The coordinator's verifier drops a second certificate for a view and epoch
/// received on its own, so consensus sees one only inside a proposal or a
/// re-vote request, or as one of another epoch. It keeps the lock of any.
#[tokio::test]
async fn test_duplicate_timeout_certificate_lock_decides_its_block() {
    let test_data = TestData::new(2).await;
    let epoch = test_data.views[0].epoch_number;
    let lock = Some(test_data.views[0].cert1.clone());
    let mut harness = node_with_certificate2_only(&test_data).await;
    let first = timeout_cert_of(&harness, epoch, ViewNumber::new(1), None);
    harness.apply(timeout_cert_input(first)).await;

    let second = timeout_cert_of(&harness, epoch, ViewNumber::new(1), lock);
    harness.apply(timeout_cert_input(second)).await;

    assert!(any(harness.outputs(), |o| decides_view(o, 1)));
}

/// A timeout certificate's lock no later than the node's own is still kept:
/// with its block's `Certificate2` it decides the block.
#[tokio::test]
async fn test_timeout_certificate_lock_no_later_than_own_decides_its_block() {
    let test_data = TestData::new(2).await;
    let block = &test_data.views[0];
    let later = &test_data.views[1];
    let epoch = block.epoch_number;
    let mut harness = node_with_certificate2_only(&test_data).await;
    // Locked on the next block as after a restart, which brings no
    // `Certificate1` of this one.
    harness.seed_locked_block(later.proposal.data.clone(), later.cert1.clone());
    assert_eq!(
        harness.consensus.lock_view().map(|lock| lock.view),
        Some(later.view_number)
    );
    assert!(
        !any(harness.outputs(), |o| decides_view(o, 1)),
        "setup: still no Certificate1 over the block"
    );

    let tc = timeout_cert_of(
        &harness,
        epoch,
        ViewNumber::new(2),
        Some(block.cert1.clone()),
    );
    harness.apply(timeout_cert_input(tc)).await;

    assert!(any(harness.outputs(), |o| decides_view(o, 1)));
}

/// A second timeout certificate for a view the node has entered, carried in a
/// proposal for that view, still has its lock kept. A re-vote request's is in
/// `epoch_boundary_stall`.
#[tokio::test]
async fn test_carried_duplicate_timeout_certificate_lock_decides_its_block() {
    let test_data = TestData::new(2).await;
    let block = &test_data.views[0];
    let entered = &test_data.views[1];
    let epoch = block.epoch_number;
    let lock = Some(block.cert1.clone());
    let mut harness = node_with_certificate2_only(&test_data).await;
    let first = timeout_cert_of(&harness, epoch, ViewNumber::new(1), None);
    harness.apply(timeout_cert_input(first)).await;

    let mut again = block.proposal.clone();
    again.data.view_number = entered.view_number;
    again.data.view_change_evidence =
        Some(timeout_cert_of(&harness, epoch, ViewNumber::new(1), lock));
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let mut share = block.vid_share_for(&node_key);
    share.view_number = entered.view_number;
    harness
        .apply_pair((
            ConsensusInput::Proposal(entered.leader_public_key, ProposalMessage::validated(again)),
            ConsensusInput::VidShare(share),
        ))
        .await;

    assert!(any(harness.outputs(), |o| decides_view(o, 1)));
}

/// A second timeout certificate of a later epoch for a view the node has
/// entered raises the node to that epoch when a proposal carries it, as it
/// does when received on its own.
#[tokio::test]
async fn test_carried_later_timeout_certificate_raises_the_epoch() {
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, 10, test_timeout_epoch_lock()).await;
    let test_data = TestData::new(2).await;
    let block = &test_data.views[0];
    let timed_out = &test_data.views[1];
    let behind = timed_out.epoch_number;
    let ahead = behind + 1;
    harness.set_view(timed_out.view_number, behind);
    harness
        .membership_coordinator
        .membership()
        .register_epoch(ahead, [0u8; 32]);
    let membership = harness.membership_coordinator.clone();
    let certificate = |epoch| {
        let membership = membership
            .membership_for_epoch(epoch)
            .expect("the epoch resolves");
        build_timeout_cert3(
            timed_out.view_number,
            epoch,
            &membership,
            &timed_out.leader_public_key,
            &timed_out.leader_private_key,
        )
    };
    harness
        .apply(ConsensusInput::TimeoutCertificate(ValidCert::new(
            certificate(behind),
            behind,
        )))
        .await;
    assert_eq!(harness.consensus.current_epoch(), behind);

    // A proposal carries a certificate of its own epoch. Built on the anchor,
    // it is not a block the node may vote on, so its validation is withheld:
    // only the certificate it carries is under test.
    let entered = timed_out.view_number + 1;
    harness.defer_state(entered);
    let mut again = block.proposal.clone();
    again.data.view_number = entered;
    again.data.epoch = ahead;
    again.data.view_change_evidence = Some(certificate(ahead));
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let mut share = block.vid_share_for(&node_key);
    share.view_number = entered;
    share.epoch = Some(ahead);
    share.target_epoch = Some(ahead);
    // Sent by the leader of the view it is for, in its epoch.
    let leader = harness
        .consensus
        .leader_of(entered, ahead)
        .expect("a leader for the entered view");
    harness
        .apply_pair((
            ConsensusInput::Proposal(leader, ProposalMessage::validated(again)),
            ConsensusInput::VidShare(share),
        ))
        .await;

    assert_eq!(harness.consensus.current_epoch(), ahead);
}

/// How often the node asked for `block`.
fn proposal_requests(harness: &ConsensusHarness, block: &TestView) -> usize {
    count_matching(harness.outputs(), |o| {
        matches!(
            o,
            ConsensusOutput::RequestMissingProposal { view, leaf_commit }
                if *view == block.view_number && *leaf_commit == block.cert1.data.leaf_commit
        )
    })
}

/// A duplicate timeout certificate whose lock is later than the node's own
/// makes the node ask for the lock's block when it lacks it: the node needs
/// the block to lock on it.
#[tokio::test]
async fn test_duplicate_timeout_certificate_lock_fetches_its_block() {
    let test_data = TestData::new(2).await;
    let block = &test_data.views[0];
    let epoch = block.epoch_number;
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, 10, test_timeout_epoch_lock()).await;
    let first = timeout_cert_of(&harness, epoch, ViewNumber::new(1), None);
    harness.apply(timeout_cert_input(first)).await;
    assert_eq!(
        proposal_requests(&harness, block),
        0,
        "setup: nothing to fetch yet"
    );

    let second = timeout_cert_of(
        &harness,
        epoch,
        ViewNumber::new(1),
        Some(block.cert1.clone()),
    );
    harness.apply(timeout_cert_input(second)).await;

    assert!(proposal_requests(&harness, block) > 0);
}

/// A timeout certificate for a view the node has left, whose lock is later
/// than the node's own, makes the node ask for the lock's block when it lacks
/// it.
#[tokio::test]
async fn test_stale_timeout_certificate_lock_fetches_its_block() {
    let test_data = TestData::new(2).await;
    let block = &test_data.views[0];
    let epoch = block.epoch_number;
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, 10, test_timeout_epoch_lock()).await;
    harness.set_view(ViewNumber::new(4), epoch);

    let stale = timeout_cert_of(
        &harness,
        epoch,
        ViewNumber::new(1),
        Some(block.cert1.clone()),
    );
    harness.apply(timeout_cert_input(stale)).await;

    assert!(proposal_requests(&harness, block) > 0);
}

/// The block a duplicate timeout certificate's lock asked for has its payload
/// asked for once it is fetched: the certificate is not the one stored for the
/// view, and the node needs the payload as well to lock on the block.
#[tokio::test]
async fn test_fetched_lock_block_has_its_payload_fetched() {
    let test_data = TestData::new(2).await;
    let block = &test_data.views[0];
    let epoch = block.epoch_number;
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, 10, test_timeout_epoch_lock()).await;
    let first = timeout_cert_of(&harness, epoch, ViewNumber::new(1), None);
    harness.apply(timeout_cert_input(first)).await;
    let second = timeout_cert_of(
        &harness,
        epoch,
        ViewNumber::new(1),
        Some(block.cert1.clone()),
    );
    harness.apply(timeout_cert_input(second)).await;
    assert_eq!(
        payload_requests(&harness, block.view_number),
        0,
        "setup: the block is not held yet"
    );

    harness
        .apply(ConsensusInput::FetchedProposal(block.proposal_message()))
        .await;

    assert_eq!(payload_requests(&harness, block.view_number), 1);
}

/// The block a timeout certificate's lock asked for has its payload asked for
/// however it arrives: here parked without this node's share and adopted on
/// its `Certificate2`, with the fetch still unanswered.
#[tokio::test]
async fn test_adopted_lock_block_has_its_payload_fetched() {
    let test_data = TestData::new(2).await;
    let block = &test_data.views[0];
    let epoch = block.epoch_number;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, 10, test_timeout_epoch_lock()).await;
    let first = timeout_cert_of(&harness, epoch, ViewNumber::new(1), None);
    harness.apply(timeout_cert_input(first)).await;
    let second = timeout_cert_of(
        &harness,
        epoch,
        ViewNumber::new(1),
        Some(block.cert1.clone()),
    );
    harness.apply(timeout_cert_input(second)).await;
    let (proposal, _share) = block.proposal_input_consensus(&node_key);
    harness.apply(proposal).await;
    assert_eq!(
        payload_requests(&harness, block.view_number),
        0,
        "setup: the block is parked, not held"
    );

    harness.apply(block.cert2_input()).await;

    assert_eq!(payload_requests(&harness, block.view_number), 1);
}

/// A timeout certificate's lock that decides its block still has the block's
/// payload asked for, after the decide: the block is then the newest decided
/// one, and a vote1 on a child of it needs the payload. The decide comes
/// first because it changes whether the payload is needed.
#[tokio::test]
async fn test_timeout_certificate_lock_deciding_its_block_fetches_its_payload() {
    let test_data = TestData::new(2).await;
    let block = &test_data.views[0];
    let epoch = block.epoch_number;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, 10, test_timeout_epoch_lock()).await;
    harness
        .apply_pair(block.proposal_input_consensus(&node_key))
        .await;
    harness.apply(block.cert2_input()).await;

    let tc = timeout_cert_of(
        &harness,
        epoch,
        ViewNumber::new(1),
        Some(block.cert1.clone()),
    );
    harness.apply(timeout_cert_input(tc)).await;

    let position = |wanted: &dyn Fn(&ConsensusOutput<TestTypes>) -> bool| {
        harness.outputs().iter().position(wanted)
    };
    let decided = position(&|o| decides_view(o, 1)).expect("the lock decides the block");
    let requested = position(&|o| {
        matches!(o, ConsensusOutput::RequestMissingPayload { view, .. } if *view == block.view_number)
    })
    .expect("the payload is asked for");
    assert!(decided < requested);
}

/// A duplicate timeout certificate whose lock is later than the node's own
/// makes the node ask for the payload of the lock's block when it holds the
/// block but not its payload.
#[tokio::test]
async fn test_kept_timeout_certificate_lock_fetches_its_payload() {
    let test_data = TestData::new(2).await;
    let block = &test_data.views[0];
    let epoch = block.epoch_number;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, 10, test_timeout_epoch_lock()).await;
    harness
        .apply_pair(block.proposal_input_consensus(&node_key))
        .await;
    let first = timeout_cert_of(&harness, epoch, ViewNumber::new(1), None);
    harness.apply(timeout_cert_input(first)).await;
    assert_eq!(
        payload_requests(&harness, block.view_number),
        0,
        "setup: nothing to fetch yet"
    );

    let second = timeout_cert_of(
        &harness,
        epoch,
        ViewNumber::new(1),
        Some(block.cert1.clone()),
    );
    harness.apply(timeout_cert_input(second)).await;

    assert!(payload_requests(&harness, block.view_number) > 0);
}

/// A timeout certificate whose lock is of an epoch the node has left fetches
/// no payload: the node does not lock on such a block, and votes for no child
/// of it.
#[tokio::test]
async fn test_timeout_certificate_lock_of_an_earlier_epoch_fetches_no_payload() {
    let test_data = TestData::new(2).await;
    let block = &test_data.views[0];
    let behind = block.epoch_number;
    let ahead = behind + 1;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, 10, test_timeout_epoch_lock()).await;
    harness
        .apply_pair(block.proposal_input_consensus(&node_key))
        .await;
    harness
        .membership_coordinator
        .membership()
        .register_epoch(ahead, [0u8; 32]);
    harness.set_view(ViewNumber::new(2), ahead);

    let tc = timeout_cert_of(
        &harness,
        ahead,
        ViewNumber::new(2),
        Some(block.cert1.clone()),
    );
    harness.apply(timeout_cert_input(tc)).await;

    assert!(
        harness.consensus.cert1_at(block.view_number).is_some(),
        "setup: the lock is kept"
    );
    assert_eq!(payload_requests(&harness, block.view_number), 0);
}

/// A timeout certificate whose lock is no later than the node's own fetches
/// nothing: the node has no need to lock on it.
#[tokio::test]
async fn test_timeout_certificate_lock_no_later_than_own_fetches_nothing() {
    let test_data = TestData::new(2).await;
    let block = &test_data.views[0];
    let epoch = block.epoch_number;
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, 10, test_timeout_epoch_lock()).await;
    // Locked on the block as after a restart, without its payload.
    harness.seed_locked_block(block.proposal.data.clone(), block.cert1.clone());

    let tc = timeout_cert_of(
        &harness,
        epoch,
        ViewNumber::new(1),
        Some(block.cert1.clone()),
    );
    harness.apply(timeout_cert_input(tc)).await;

    assert_eq!(payload_requests(&harness, block.view_number), 0);
}

/// A timeout certificate whose lock is on a block before the newest decided
/// one fetches nothing: neither the block nor a child of it is voted on
/// again. The newest decided block's payload is still fetched: a vote1 on a
/// child of it needs it.
#[tokio::test]
async fn test_timeout_certificate_lock_before_the_newest_decided_block_fetches_nothing() {
    let test_data = TestData::new(3).await;
    let epoch = test_data.views[0].epoch_number;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, 10, test_timeout_epoch_lock()).await;
    // Views 1 to 3 decided without their payloads, so the node locks on none.
    for view in &test_data.views {
        harness
            .apply_pair(view.proposal_input_consensus(&node_key))
            .await;
        harness.apply(view.cert1_input()).await;
    }
    harness.apply(test_data.views[2].cert2_input()).await;
    assert!(
        any(harness.outputs(), |o| decides_view(o, 3)),
        "setup: view 3 is decided"
    );
    assert_eq!(harness.consensus.lock_view(), None, "setup: no lock");

    let earlier = timeout_cert_of(
        &harness,
        epoch,
        ViewNumber::new(3),
        Some(test_data.views[1].cert1.clone()),
    );
    harness.apply(timeout_cert_input(earlier)).await;
    assert_eq!(
        payload_requests(&harness, ViewNumber::new(2)),
        0,
        "a block before the newest decided one"
    );

    let newest = timeout_cert_of(
        &harness,
        epoch,
        ViewNumber::new(3),
        Some(test_data.views[2].cert1.clone()),
    );
    harness.apply(timeout_cert_input(newest)).await;
    assert!(
        payload_requests(&harness, ViewNumber::new(3)) > 0,
        "the newest decided block"
    );
}

/// A timeout certificate whose lock is on a block before the newest decided
/// one does not fetch that block either, when the node lacks it.
#[tokio::test]
async fn test_timeout_certificate_lock_before_the_newest_decided_block_fetches_no_block() {
    let test_data = TestData::new(3).await;
    let epoch = test_data.views[0].epoch_number;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, 10, test_timeout_epoch_lock()).await;
    // View 3 decided, without view 2's block, which its proposal asks for.
    for view in [&test_data.views[0], &test_data.views[2]] {
        harness
            .apply_pair(view.proposal_input_consensus(&node_key))
            .await;
        harness.apply(view.cert1_input()).await;
    }
    harness.apply(test_data.views[2].cert2_input()).await;
    assert!(
        any(harness.outputs(), |o| decides_view(o, 3)),
        "setup: view 3 is decided"
    );
    let earlier = &test_data.views[1];
    let requests = |harness: &ConsensusHarness| {
        count_matching(harness.outputs(), |o| {
            matches!(
                o,
                ConsensusOutput::RequestMissingProposal { view, .. } if *view == earlier.view_number
            )
        })
    };
    let before = requests(&harness);

    let tc = timeout_cert_of(
        &harness,
        epoch,
        ViewNumber::new(3),
        Some(earlier.cert1.clone()),
    );
    harness.apply(timeout_cert_input(tc)).await;

    assert_eq!(requests(&harness), before);
}

/// A timeout makes the node ask for the payload of the newest decided block
/// when a proposal built on it waits for it: a vote1 needs the parent's
/// payload, decided or not.
#[tokio::test]
async fn test_timeout_fetches_the_newest_decided_blocks_payload() {
    let test_data = TestData::new(4).await;
    let epoch = test_data.views[0].epoch_number;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, 10, test_timeout_epoch_lock()).await;
    // Views 1 to 3 decided without their payloads, and view 4 built on view 3.
    for view in &test_data.views[..3] {
        harness
            .apply_pair(view.proposal_input_consensus(&node_key))
            .await;
        harness.apply(view.cert1_input()).await;
    }
    harness.apply(test_data.views[2].cert2_input()).await;
    harness
        .apply_pair(test_data.views[3].proposal_input_consensus(&node_key))
        .await;
    assert!(
        any(harness.outputs(), |o| decides_view(o, 3)),
        "setup: view 3 is decided"
    );
    assert_eq!(
        payload_requests(&harness, ViewNumber::new(3)),
        0,
        "setup: nothing asked for yet"
    );

    let tc = timeout_cert_of(&harness, epoch, ViewNumber::new(5), None);
    harness.apply(timeout_cert_input(tc)).await;

    assert!(payload_requests(&harness, ViewNumber::new(3)) > 0);
}

/// A duplicate timeout certificate whose lock certifies a block the node holds
/// without its share adopts that block: with its payload, the node then locks
/// on it. Nothing else here vouches for the parked block.
#[tokio::test]
async fn test_duplicate_timeout_certificate_lock_adopts_a_parked_block() {
    let test_data = TestData::new(2).await;
    let block = &test_data.views[0];
    let epoch = block.epoch_number;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, 10, test_timeout_epoch_lock()).await;
    let (proposal, _share) = block.proposal_input_consensus(&node_key);
    harness.apply(proposal).await;
    harness.apply(block.block_reconstructed_input()).await;
    let first = timeout_cert_of(&harness, epoch, ViewNumber::new(1), None);
    harness.apply(timeout_cert_input(first)).await;
    assert_eq!(
        harness.consensus.lock_view(),
        None,
        "setup: the block is parked"
    );

    let second = timeout_cert_of(
        &harness,
        epoch,
        ViewNumber::new(1),
        Some(block.cert1.clone()),
    );
    harness.apply(timeout_cert_input(second)).await;

    assert_eq!(
        harness.consensus.lock_view().map(|lock| lock.view),
        Some(block.view_number)
    );
}

/// A timeout certificate for a view the node has left still has its lock
/// kept.
#[tokio::test]
async fn test_stale_timeout_certificate_lock_decides_its_block() {
    let test_data = TestData::new(2).await;
    let mut harness = node_with_certificate2_only(&test_data).await;
    let epoch = test_data.views[0].epoch_number;
    harness.set_view(ViewNumber::new(4), epoch);
    let lock = Some(test_data.views[0].cert1.clone());

    let tc = timeout_cert_of(&harness, epoch, ViewNumber::new(1), lock);
    harness.apply(timeout_cert_input(tc)).await;

    assert!(any(harness.outputs(), |o| decides_view(o, 1)));
    assert_eq!(*harness.consensus.current_view(), 4, "the view stays");
}

/// A timeout certificate for a view the node has left still raises it to a
/// later epoch the certificate is of, without moving its view.
#[tokio::test]
async fn test_stale_timeout_certificate_raises_the_epoch() {
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, 10, test_timeout_epoch_lock()).await;
    let test_data = TestData::new(2).await;
    let timed_out = &test_data.views[1];
    let behind = timed_out.epoch_number;
    let ahead = behind + 1;
    let here = timed_out.view_number + 3;
    harness.set_view(here, behind);
    harness
        .membership_coordinator
        .membership()
        .register_epoch(ahead, [0u8; 32]);
    let membership = harness
        .membership_coordinator
        .membership_for_epoch(ahead)
        .expect("the epoch resolves");

    harness
        .apply(ConsensusInput::TimeoutCertificate(ValidCert::new(
            build_timeout_cert3(
                timed_out.view_number,
                ahead,
                &membership,
                &timed_out.leader_public_key,
                &timed_out.leader_private_key,
            ),
            ahead,
        )))
        .await;

    assert_eq!(harness.consensus.current_epoch(), ahead);
    assert_eq!(harness.consensus.current_view(), here);
    assert_eq!(count_matching(harness.outputs(), is_view_changed), 0);
}

/// A timeout certificate that does not bind its epoch is refused once the
/// timeout epoch version is in effect. Its epoch is a field the sender chooses,
/// covered by none of the signatures, and consensus adopts that epoch on the
/// view change.
#[tokio::test]
async fn test_unbound_timeout_certificate_is_refused_when_upgraded() {
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, 10, test_timeout_epoch_lock()).await;
    let test_data = TestData::new(2).await;
    let view = &test_data.views[1];
    let membership = harness
        .membership_coordinator
        .membership_for_epoch(view.epoch_number)
        .expect("the epoch resolves");
    let signers: Vec<u64> = (0..10).collect();
    let cert = ConsensusInput::TimeoutCertificate(ValidCert::new(
        build_timeout_cert2_signed_by(view.view_number, view.epoch_number, &membership, &signers),
        view.epoch_number,
    ));
    assert!(
        matches!(&cert, ConsensusInput::TimeoutCertificate(c) if !c.cert().binds_epoch()),
        "the test certificate must be the unbound form"
    );

    harness.apply(cert).await;

    assert!(
        !any(harness.outputs(), is_view_changed),
        "an unbound timeout certificate must not advance the view"
    );
}

/// The quorum data predicates accept every shape an honest vote produces and
/// reject the rest.
///
/// The intake checks are only as good as these, and a predicate that returned
/// `true` unconditionally would leave every other test green.
#[test]
fn test_quorum_data_well_formedness() {
    let height = 10;
    let leaf_commit = Commitment::default_commitment_no_preimage();
    let vote1 = |epoch: Option<u64>, block_number: Option<u64>| QuorumData2::<TestTypes> {
        leaf_commit,
        epoch: epoch.map(EpochNumber::new),
        block_number,
    };
    assert!(
        vote1(Some(1), Some(0)).is_well_formed(epoch_length(height)),
        "genesis"
    );
    assert!(
        vote1(Some(1), Some(10)).is_well_formed(epoch_length(height)),
        "an epoch's last block"
    );
    assert!(
        vote1(Some(2), Some(11)).is_well_formed(epoch_length(height)),
        "the next epoch's first block"
    );
    assert!(
        !vote1(Some(2), Some(10)).is_well_formed(epoch_length(height)),
        "an epoch its height is not in"
    );
    assert!(
        !vote1(Some(1), Some(11)).is_well_formed(epoch_length(height)),
        "an epoch its height has left"
    );
    assert!(
        !vote1(None, Some(10)).is_well_formed(epoch_length(height)),
        "no epoch"
    );
    assert!(
        !vote1(Some(1), None).is_well_formed(epoch_length(height)),
        "no block number"
    );

    let vote2 = |epoch: u64, block_number: u64| Vote2Data::<TestTypes> {
        leaf_commit,
        epoch: EpochNumber::new(epoch),
        block_number,
    };
    assert!(
        vote2(1, 10).is_well_formed(epoch_length(height)),
        "an epoch's last block"
    );
    assert!(
        vote2(2, 11).is_well_formed(epoch_length(height)),
        "the next epoch's first block"
    );
    assert!(
        !vote2(2, 10).is_well_formed(epoch_length(height)),
        "an epoch its height is not in"
    );
}

/// A timeout vote whose signed data names another view than the one it is cast
/// in is not well formed, in either wire form.
///
/// The signature covers both, so an honest signer always sets them equal, but
/// the certificate formed from such votes would advance a node on the strength
/// of one view while its signers attested to another.
#[test]
fn test_timeout_vote_naming_another_view_is_not_well_formed() {
    let (_, private_key) = BLSPubKey::generated_from_seed_indexed([0u8; 32], 0);
    let view = ViewNumber::new(3);
    let epoch = EpochNumber::genesis();

    let unbound = |named: ViewNumber| {
        TimeoutVote::V2(
            SimpleVote::<TestTypes, TimeoutData2>::create_signed_vote(
                TimeoutData2 {
                    view: named,
                    epoch: Some(epoch),
                },
                view,
                &test_signer(&private_key),
                &test_upgrade_lock::<TestTypes>(),
            )
            .expect("signs"),
        )
    };
    // An epoch binding vote's data is built from its view, so it cannot name
    // another one.
    let bound = TimeoutVote::V3(
        TimeoutBallot::sign(
            view,
            epoch,
            None,
            &test_signer(&private_key),
            &test_timeout_epoch_lock::<TestTypes>(),
        )
        .expect("signs"),
    );

    assert!(unbound(view).is_well_formed());
    assert!(!unbound(view + 1).is_well_formed());
    assert!(bound.is_well_formed());
}

/// A timeout certificate for view 0 does not stop the view-1 leader proposing.
///
/// A timeout certificate for view 0 is stored under view 1, which sends
/// `maybe_propose` down the timeout path, and that path builds on
/// `locked_cert` rather than on the certificate for the previous view. It
/// still proposes because `seed_parent` installs the genesis QC as the lock as
/// well as the certificate, so a fresh node always has one. The same leader
/// with the same header and block, but no certificate, is the control.
#[tokio::test]
async fn test_view_one_leader_proposes_after_a_genesis_timeout() {
    let test_data = TestData::new(2).await;
    let leader_index = node_index_for_key(&test_data.views[0].leader_public_key);

    assert!(
        view_one_proposed_from_genesis(leader_index, &test_data, false).await,
        "setup: without a timeout the leader proposes view 1 on the genesis QC"
    );
    assert!(
        view_one_proposed_from_genesis(leader_index, &test_data, true).await,
        "a timeout certificate for view 0 must not stop the view-1 leader proposing"
    );
}

/// Whether the node at `leader_index`, started at genesis as
/// `Coordinator::maker` starts it, sends a proposal for view 1, optionally
/// after a timeout certificate for view 0.
async fn view_one_proposed_from_genesis(
    leader_index: u64,
    test_data: &TestData,
    genesis_timed_out: bool,
) -> bool {
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(leader_index, 10, test_timeout_epoch_lock()).await;
    let epoch = EpochNumber::genesis();
    let genesis_leaf = harness.consensus.last_decided_leaf().clone();
    let genesis_cert1 = build_genesis_cert1(&genesis_leaf);
    let genesis_proposal = build_genesis_proposal(&genesis_leaf);
    harness
        .consensus
        .seed_parent(genesis_cert1, genesis_proposal.clone(), std::iter::empty());

    if genesis_timed_out {
        let membership = harness
            .membership_coordinator
            .membership_for_epoch(epoch)
            .expect("the genesis epoch resolves");
        let certificate = build_timeout_cert3(
            ViewNumber::genesis(),
            epoch,
            &membership,
            &test_data.views[0].leader_public_key,
            &test_data.views[0].leader_private_key,
        );
        harness.apply(timeout_cert_input(certificate)).await;
    }

    let view = ViewNumber::new(1);
    let parent: Leaf2<TestTypes> = genesis_proposal.into();
    let block = MockBlock::new();
    let header = TestBlockHeader::new(
        &parent,
        VidCommitment::V2(block.payload_commitment),
        block.builder_commitment,
        block.metadata,
        TEST_VERSIONS.test.base,
    );
    harness
        .apply(ConsensusInput::HeaderCreated(view, parent.commit(), header))
        .await;
    harness
        .apply(ConsensusInput::BlockBuilt {
            view,
            epoch,
            payload: block.block,
            metadata: block.metadata,
            payload_commitment: block.payload_commitment,
        })
        .await;

    any(harness.outputs(), |o| is_proposal_for_view(o, 1))
}

/// All inputs are processed regardless of timeout_view, but vote1 is
/// suppressed for views <= timeout_view.
#[tokio::test]
async fn test_timeout_filters_vote1_not_processing() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(6).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    // Reach view 3, then time it out.
    harness.apply(test_data.views[1].cert1_input()).await;
    harness
        .apply(ConsensusInput::Timeout(ViewNumber::new(3)))
        .await;

    // Send stale proposal (view 2, which is <= timeout_view 3).
    // It is still processed (state validation requested) but vote1 is suppressed.
    harness
        .apply_pair(test_data.views[1].proposal_input_consensus(&node_key))
        .await;

    // Send fresh proposal (view 4, which is > timeout_view 3)
    harness
        .apply_pair(test_data.views[3].proposal_input_consensus(&node_key))
        .await;

    // Both proposals are processed.
    assert_eq!(2, count_matching(harness.outputs(), is_request_state));

    // No vote1 for any view — the stale view is suppressed and the fresh
    // view lacks block reconstruction.
    assert!(
        !any(harness.outputs(), is_vote1),
        "Vote1 should not fire for a timed-out view"
    );
}

/// Vote1 fires for sequential views when all preconditions are met.
#[tokio::test]
async fn test_vote1_for_sequential_views() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[0].block_reconstructed_input())
        .await;

    harness
        .apply_pair(test_data.views[1].proposal_input_consensus(&node_key))
        .await;

    assert_eq!(
        count_matching(harness.outputs(), is_vote1),
        2,
        "Vote1 should fire for sequential views"
    );
}

/// A re-seeded parent proposal (not re-received over the network) lets the node
/// vote1 on the child built on it, mirroring `Coordinator::maker`.
#[tokio::test]
async fn test_vote1_with_seeded_parent_proposal() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    // Restart: re-seed the validated view-1 proposal and mark its block reconstructed.
    harness.seed_proposals([test_data.views[0].proposal.data.clone()]);
    harness
        .apply(test_data.views[0].block_reconstructed_input())
        .await;

    // The view-2 proposal arrives and builds on the re-seeded parent.
    harness
        .apply_pair(test_data.views[1].proposal_input_consensus(&node_key))
        .await;

    assert!(
        any(harness.outputs(), is_vote1),
        "vote1 should fire on the child using the re-seeded parent proposal"
    );
}

/// A restored lock certifying the parent lets the node vote1 without
/// re-reconstructing the parent block (nothing in `blocks_reconstructed`).
#[tokio::test]
async fn test_vote1_parent_reconstruction_from_lock() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    // Restart: re-seed the parent proposal and restore the lock that certifies
    // it, without marking its block reconstructed in memory. The trace records
    // its payload as held, which a lock implies.
    harness.seed_locked_block(
        test_data.views[0].proposal.data.clone(),
        test_data.views[0].cert1.clone(),
    );

    harness
        .apply_pair(test_data.views[1].proposal_input_consensus(&node_key))
        .await;

    assert!(
        any(harness.outputs(), is_vote1),
        "vote1 should fire when the restored lock certifies the parent block"
    );
}

/// Control for `test_vote1_with_seeded_parent_proposal`: parent block
/// reconstructed but proposal absent, so `maybe_vote_1` bails and no vote fires.
#[tokio::test]
async fn test_vote1_blocked_without_parent_proposal() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    harness
        .apply(test_data.views[0].block_reconstructed_input())
        .await;

    harness
        .apply_pair(test_data.views[1].proposal_input_consensus(&node_key))
        .await;

    assert!(
        !any(harness.outputs(), is_vote1),
        "vote1 must not fire when the parent proposal is unavailable"
    );
}

/// Holding the parent proposal is not enough: the vote1 on its child waits for
/// the parent's payload.
#[tokio::test]
async fn test_vote1_waits_for_parent_payload() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let child = *test_data.views[1].view_number;

    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply_pair(test_data.views[1].proposal_input_consensus(&node_key))
        .await;
    assert!(
        !any(harness.outputs(), |o| is_vote1_for_view(o, child)),
        "vote1 must not fire before the parent's payload is held"
    );

    harness
        .apply(test_data.views[0].block_reconstructed_input())
        .await;
    assert!(
        any(harness.outputs(), |o| is_vote1_for_view(o, child)),
        "vote1 should fire once the parent's payload is held"
    );
}

/// A proposal that arrives after one extending it unblocks the vote1 on the
/// later one at once. Nothing else for the later view may arrive to retry it.
#[tokio::test]
async fn test_vote1_on_child_when_its_parent_proposal_arrives_later() {
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, 10, test_timeout_epoch_lock()).await;
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let (parent, child) = (&test_data.views[0], &test_data.views[1]);

    harness.apply(parent.block_reconstructed_input()).await;
    harness
        .apply_pair(child.proposal_input_consensus(&node_key))
        .await;
    assert!(
        !any(harness.outputs(), |o| is_vote1_for_view(o, 2)),
        "setup: no vote1 on the child without its parent"
    );

    // Applied by hand: the harness would answer the storage requests, and a
    // confirmation is an input that retries votes too.
    let (proposal, share) = parent.proposal_input_consensus(&node_key);
    let mut outbox = Outbox::new();
    harness.consensus.apply(proposal, &mut outbox);
    harness.consensus.apply(share, &mut outbox);
    assert!(
        harness
            .consensus
            .held_back()
            .iter()
            .any(|held| held.kind == HeldKind::Vote1 && held.key.0 == child.view_number),
        "the node decides on the child's vote1 when the parent's proposal arrives"
    );
}

/// Vote1 fires for view 1 (genesis parent) — parent checks are skipped.
#[tokio::test]
async fn test_vote1_genesis_parent() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(2).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;

    assert!(
        any(harness.outputs(), is_vote1),
        "Vote1 should fire for view 1 with genesis parent"
    );
}

/// Vote2 requires Certificate1 + BlockReconstructed + Proposal.
/// Without Certificate1, no Vote2 is sent. View 2's proposal carries view 1's
/// certificate, so only view 2 lacks one.
#[tokio::test]
async fn test_vote2_missing_cert1() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[0].block_reconstructed_input())
        .await;

    harness
        .apply_pair(test_data.views[1].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[1].block_reconstructed_input())
        .await;

    assert!(
        !any(harness.outputs(), |o| is_vote2_for_view(o, 2)),
        "Vote2 should not be sent without Certificate1"
    );
}

/// Vote2 is sent when Certificate1 arrives after proposal.
#[tokio::test]
async fn test_vote2_with_cert1() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[0].block_reconstructed_input())
        .await;

    harness
        .apply_pair(test_data.views[1].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[1].block_reconstructed_input())
        .await;
    harness.apply(test_data.views[1].cert1_input()).await;

    assert!(
        any(harness.outputs(), is_vote2),
        "Vote2 should be sent when cert1 is present"
    );
}

/// Certificates of two epochs at one view, both held by the time the block is
/// reconstructed, each move the lock, so that it ends on the later one, but the
/// node votes2 at the view once.
#[tokio::test]
async fn test_two_epochs_at_one_view_draw_one_vote2() {
    // Tests behaviour before 0.7: under the certificate rule a node votes2
    // once per epoch.
    crate::helpers::pin_test_version(versions::NEW_PROTOCOL_VERSION);
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let at = &test_data.views[1];
    let parent = &test_data.views[0];
    harness
        .apply_pair(parent.proposal_input_consensus(&node_key))
        .await;
    harness.apply(parent.block_reconstructed_input()).await;
    harness
        .apply_pair(at.proposal_input_consensus(&node_key))
        .await;

    // The same payload, proposed again as the next epoch's at the same view.
    // The epoch is not part of a leaf's commitment, so another field makes it
    // a different block; otherwise it would replace the first in the node's
    // proposals.
    let mut later = at.proposal.data.clone();
    later.epoch = at.epoch_number + 1;
    later.next_drb_result = Some([1; 32]);
    assert_ne!(
        proposal_commitment(&later),
        proposal_commitment(&at.proposal.data)
    );
    harness.consensus.seed_proposals([later.clone()]);
    let membership = mock_membership()
        .membership_for_epoch(later.epoch)
        .expect("the next epoch resolves");
    let (_, private_key) = BLSPubKey::generated_from_seed_indexed([0; 32], 0);
    let later_cert1 = build_cert1(
        proposal_commitment(&later),
        later.epoch,
        BlockHeader::<TestTypes>::block_number(&later.block_header),
        &membership,
        at.view_number,
        &private_key,
    );

    harness.apply(at.cert1_input()).await;
    harness
        .apply(ConsensusInput::Certificate1(ValidCert::new(
            later_cert1.clone(),
            later.epoch,
        )))
        .await;

    harness.apply(at.block_reconstructed_input()).await;

    assert_eq!(
        harness.consensus.lock_view(),
        Some(LockView::of(&later_cert1)),
        "the lock ends on the later epoch's certificate"
    );
    assert_eq!(
        count_matching(harness.outputs(), |o| is_vote2_for_view(o, *at.view_number)),
        1,
        "one vote2 at the view"
    );
}

/// Full single-view decision: proposal → vote1, cert1 → vote2, cert2 → decide.
#[tokio::test]
async fn test_single_view_decide() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[0].block_reconstructed_input())
        .await;

    harness
        .apply_pair(test_data.views[1].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[1].block_reconstructed_input())
        .await;
    harness.apply(test_data.views[1].cert1_input()).await;
    harness.apply(test_data.views[1].cert2_input()).await;

    assert!(any(harness.outputs(), is_vote1), "Vote1 should be sent");
    assert!(any(harness.outputs(), is_vote2), "Vote2 should be sent");
    assert!(
        any(harness.outputs(), is_leaf_decided),
        "Leaf should be decided after cert2"
    );
}

/// A payload this node obtained before the view decides rides along on the
/// decided leaf, so consumers need not pair the decide with a later
/// `BlockPayloadReconstructed`.
#[tokio::test]
async fn test_decide_carries_obtained_payload() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    for view in &test_data.views[..2] {
        harness
            .apply_pair(view.proposal_input_consensus(&node_key))
            .await;
        harness.apply(view.block_reconstructed_input()).await;
    }
    harness.apply(test_data.views[1].cert1_input()).await;
    harness.apply(test_data.views[1].cert2_input()).await;

    let decided: Vec<_> = harness
        .outputs()
        .iter()
        .filter_map(|output| match output {
            ConsensusOutput::LeafDecided { leaves, .. } => Some(leaves),
            _ => None,
        })
        .flatten()
        .collect();
    assert!(!decided.is_empty(), "cert2 should decide");
    for leaf in decided {
        let view = leaf.view_number();
        let obtained = test_data
            .views
            .iter()
            .find(|v| v.view_number == view)
            .expect("decided a view the test did not drive");
        assert_eq!(
            leaf.block_payload().as_ref(),
            Some(&obtained.payload),
            "decided leaf at view {view:?} should carry the payload obtained for it"
        );
    }
}

/// A proposal parked without this node's VID share is adopted once a Cert2
/// vouches for it, and that adoption announces the proposal so the
/// reconstructor can pin the view and admit the voters' broadcast shares. A
/// proposal paired with the node's own share never needs the announcement.
#[tokio::test]
async fn test_certified_proposal_without_own_share_is_announced() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let view = &test_data.views[0];

    // The leader's unicast of this node's share never arrives: only the
    // broadcast proposal does, so it parks unpaired.
    let (proposal, _own_share) = view.proposal_input_consensus(&node_key);
    harness.apply(proposal).await;
    assert!(
        !any(harness.outputs(), is_proposal_certified),
        "a live proposal awaiting its share is not yet certified"
    );

    harness.apply(view.cert1_input()).await;
    harness.apply(view.cert2_input()).await;

    let certified: Vec<_> = harness
        .outputs()
        .iter()
        .filter_map(|output| match output {
            ConsensusOutput::ProposalCertified(proposal) => Some(proposal),
            _ => None,
        })
        .collect();
    assert_eq!(
        certified.len(),
        1,
        "adopting the parked proposal on the cert2 announces it once"
    );
    assert_eq!(certified[0].view_number, view.view_number);
    assert_eq!(
        BlockHeader::<TestTypes>::payload_commitment(&certified[0].block_header),
        VidCommitment::V2(view.vid_commitment()),
        "the announcement carries the header the reconstructor pins to"
    );
    assert!(
        any(harness.outputs(), is_leaf_decided),
        "the view decides on the certificates even without the payload"
    );

    // Control: a proposal that pairs with the node's own share takes the
    // live path and is never announced as certified.
    let mut paired = ConsensusHarness::new(0).await;
    paired
        .apply_pair(view.proposal_input_consensus(&node_key))
        .await;
    paired.apply(view.cert1_input()).await;
    paired.apply(view.cert2_input()).await;
    assert!(
        !any(paired.outputs(), is_proposal_certified),
        "a proposal paired with this node's share is not announced as certified"
    );
}

/// Under the certificate rule, a proposal without this node's VID share that
/// arrives after the `Certificate2` over it is adopted on its word, as one
/// arriving before it is, and its view decides.
#[tokio::test]
async fn test_proposal_after_its_certificates_is_adopted() {
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, 10, test_timeout_epoch_lock()).await;
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let view = &test_data.views[0];

    harness.apply(view.cert1_input()).await;
    harness.apply(view.cert2_input()).await;
    assert!(
        !any(harness.outputs(), is_leaf_decided),
        "nothing decides without the block"
    );

    let (proposal, _own_share) = view.proposal_input_consensus(&node_key);
    harness.apply(proposal).await;
    assert!(
        any(harness.outputs(), is_proposal_certified),
        "the proposal is adopted on the certificates already held"
    );
    assert!(
        any(harness.outputs(), is_leaf_decided),
        "and its view decides"
    );
}

/// A `Certificate2` names its block by number as well as by leaf: one whose
/// number is not that of the block it names decides nothing.
#[tokio::test]
async fn test_cert2_of_another_block_number_decides_nothing() {
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, 10, test_timeout_epoch_lock()).await;
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let view = &test_data.views[0];
    harness
        .apply_pair(view.proposal_input_consensus(&node_key))
        .await;
    harness.apply(view.block_reconstructed_input()).await;
    harness.apply(view.cert1_input()).await;

    let block = BlockHeader::<TestTypes>::block_number(&view.proposal.data.block_header);
    let membership = mock_membership()
        .membership_for_epoch(view.epoch_number)
        .unwrap();
    let (_, private_key) = BLSPubKey::generated_from_seed_indexed([0; 32], 0);
    let misnumbered = build_cert2(
        proposal_commitment(&view.proposal.data),
        view.epoch_number,
        block + 1,
        &membership,
        view.view_number,
        &private_key,
    );
    harness
        .apply(ConsensusInput::Certificate2(ValidCert::new(
            misnumbered,
            view.epoch_number,
        )))
        .await;
    assert!(
        !any(harness.outputs(), is_leaf_decided),
        "a certificate naming another block number decides nothing"
    );
}

/// A block whose child was decided first, its own proposal missing then, is
/// decided once the fetched proposal arrives: the gap is filled, not left.
#[tokio::test]
async fn test_fetched_proposal_fills_a_gap_behind_a_decided_child() {
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, 10, test_timeout_epoch_lock()).await;
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let (parent, child) = (&test_data.views[0], &test_data.views[1]);

    harness.apply(parent.cert1_input()).await;
    harness.apply(parent.cert2_input()).await;
    harness
        .apply_pair(child.proposal_input_consensus(&node_key))
        .await;
    harness.apply(child.cert1_input()).await;
    harness.apply(child.cert2_input()).await;
    assert!(
        any(harness.outputs(), |o| decides_view(o, 2)),
        "setup: the child is decided"
    );
    assert!(
        !any(harness.outputs(), |o| decides_view(o, 1)),
        "setup: the parent is not, its proposal missing"
    );

    harness
        .apply(ConsensusInput::FetchedProposal(parent.proposal_message()))
        .await;
    assert!(
        any(harness.outputs(), |o| decides_view(o, 1)),
        "the fetched parent is decided"
    );
}

/// Obtaining a Cert2 broadcasts it once so peers that missed the vote2s can
/// still decide, and a re-delivered Cert2 for the same view is not re-broadcast.
#[tokio::test]
async fn test_cert2_broadcast_once() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[0].block_reconstructed_input())
        .await;
    harness
        .apply_pair(test_data.views[1].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[1].block_reconstructed_input())
        .await;
    harness.apply(test_data.views[1].cert1_input()).await;
    harness.apply(test_data.views[1].cert2_input()).await;

    assert_eq!(
        count_matching(harness.outputs(), is_send_cert2),
        1,
        "obtaining a cert2 should broadcast it exactly once"
    );

    harness.apply(test_data.views[1].cert2_input()).await;
    assert_eq!(
        count_matching(harness.outputs(), is_send_cert2),
        1,
        "a re-delivered cert2 must not be re-broadcast"
    );

    // View 1 decided as an ancestor of view 2, so its cert2 was never
    // assembled locally.
    harness.apply(test_data.views[0].cert2_input()).await;
    assert_eq!(
        count_matching(harness.outputs(), is_send_cert2),
        1,
        "a cert2 for an already-decided view must not be relayed"
    );
}

/// A certificate is relayed where its votes are BLS signatures and withheld
/// where they are SLH-DSA signatures.
///
/// The stake tables of `ConsensusHarness` hold BLS keys only, so the tests
/// below reach the withheld side through `withhold_certificates_from`, and
/// reach the relayed side through the scheme of their stake tables. The
/// tests in `certificate_relay` reach both through stake tables.
#[test]
fn test_certificate_relay_follows_the_signature_scheme() {
    assert_eq!(
        CertificateRelay::of(SchemeId::Bls),
        CertificateRelay::Broadcast
    );
    assert_eq!(
        CertificateRelay::of(SchemeId::SlhDsa),
        CertificateRelay::Withheld
    );
}

/// Lock on the Cert1 of views 1 and 2, and obtain the Cert2 of view 2.
/// Returns the views the node was given.
async fn lock_twice_and_obtain_cert2(harness: &mut ConsensusHarness) -> TestData {
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    for view in &test_data.views[0..2] {
        harness
            .apply_pair(view.proposal_input_consensus(&node_key))
            .await;
        harness.apply(view.block_reconstructed_input()).await;
    }
    harness.apply(test_data.views[1].cert1_input()).await;
    harness.apply(test_data.views[1].cert2_input()).await;
    test_data
}

/// Where an epoch's certificates are withheld, a node sends on neither the
/// Cert1 it locks on nor the Cert2 it obtains, and still votes and decides.
/// It says that it holds them instead.
#[tokio::test]
async fn test_withheld_certificates_are_not_relayed() {
    let mut harness = ConsensusHarness::new(0).await;
    harness
        .consensus
        .withhold_certificates_from(EpochNumber::genesis());

    let test_data = lock_twice_and_obtain_cert2(&mut harness).await;

    assert_eq!(count_matching(harness.outputs(), is_send_cert1), 0);
    assert_eq!(count_matching(harness.outputs(), is_send_cert2), 0);
    let [first, second, _] = &test_data.views[..] else {
        panic!("three views");
    };
    let hints: Vec<_> = harness
        .outputs()
        .iter()
        .filter(|output| is_send_certificate_hint(output))
        .cloned()
        .collect();
    assert_eq!(
        hints,
        [
            CertificateId::of_certificate1(&first.cert1),
            CertificateId::of_certificate1(&second.cert1),
            CertificateId::of_certificate2(&second.cert2),
        ]
        .map(ConsensusOutput::SendCertificateHint),
        "the node announces each Cert1 as it locks on it and the Cert2 it obtained"
    );
    assert_eq!(
        harness.consensus.lock_view().map(|lock| lock.view),
        Some(ViewNumber::new(2)),
        "the node locks on a certificate it does not relay"
    );
    assert!(
        any(harness.outputs(), |o| is_vote2_for_view(o, 2)),
        "the node casts its vote2 on a certificate it does not relay"
    );
    assert!(
        any(harness.outputs(), is_leaf_decided),
        "the node decides on a Cert2 it does not relay"
    );
}

/// A root QC carried by catch-up is enough to lock and decide. A peer
/// asking for it also needs the state certificate to propose on the root.
#[tokio::test]
async fn a_locked_root_is_announced_once_the_pair_is_complete() {
    let root = TestData::epoch_root().await;
    let id = CertificateId::of_certificate1(&root.cert1);
    let mut harness = ConsensusHarness::new(0).await;
    harness.consensus.withhold_certificates_from(id.epoch);
    harness.seed_proposals([root.proposal.data.clone()]);
    harness.apply(root.block_reconstructed_input()).await;
    harness
        .apply(ConsensusInput::AdvanceView(ValidCert::new(
            root.cert1.clone(),
            id.epoch,
        )))
        .await;
    assert_eq!(
        harness.consensus.lock_view(),
        Some(LockView::of(&root.cert1))
    );
    let hints = |harness: &ConsensusHarness| {
        count_matching(
            harness.outputs(),
            |out| matches!(out, ConsensusOutput::SendCertificateHint(hint) if *hint == id),
        )
    };
    assert_eq!(hints(&harness), 0, "a bare QC cannot be served");

    harness.apply(root.cert2_input()).await;
    assert!(any(harness.outputs(), |out| decides_view(
        out,
        id.view.u64()
    )));
    assert!(harness.consensus.wants_cert1(id.view, id.epoch));

    harness.apply(root.cert1_input()).await;
    harness.apply(root.cert1_input()).await;
    assert_eq!(hints(&harness), 1);
    assert!(!harness.consensus.wants_cert1(id.view, id.epoch));
}

#[tokio::test]
async fn a_child_proposal_completes_and_announces_a_bare_root() {
    let data = TestData::new_with_epoch_height(6, 10).await;
    let root = &data.views[4];
    let child = &data.views[5];
    let id = CertificateId::of_certificate1(&root.cert1);
    let mut harness = ConsensusHarness::new(0).await;
    harness.consensus.withhold_certificates_from(id.epoch);
    harness.seed_proposals([root.proposal.data.clone()]);
    harness.apply(root.block_reconstructed_input()).await;
    harness
        .apply(ConsensusInput::AdvanceView(ValidCert::new(
            root.cert1.clone(),
            id.epoch,
        )))
        .await;
    assert!(harness.consensus.state_cert_of(&root.cert1).is_none());

    let key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    harness
        .apply_pair(child.proposal_input_consensus(&key))
        .await;

    assert!(harness.consensus.state_cert_of(&root.cert1).is_some());
    assert_eq!(
        count_matching(harness.outputs(), |out| {
            matches!(out, ConsensusOutput::SendCertificateHint(hint) if *hint == id)
        }),
        1
    );
}

/// Where certificates are relayed, a node sent the root QC when it locked on
/// it. The state certificate that arrives later is no reason to send it again.
#[tokio::test]
async fn a_relayed_root_is_not_sent_again_once_the_pair_is_complete() {
    let root = TestData::epoch_root().await;
    let mut harness = ConsensusHarness::new(0).await;
    harness.seed_proposals([root.proposal.data.clone()]);
    harness.apply(root.block_reconstructed_input()).await;
    harness
        .apply(ConsensusInput::Certificate1(ValidCert::new(
            root.cert1.clone(),
            root.epoch_number,
        )))
        .await;
    assert_eq!(
        harness.consensus.lock_view(),
        Some(LockView::of(&root.cert1))
    );
    assert_eq!(count_matching(harness.outputs(), is_send_cert1), 1);

    harness.apply(root.cert1_input()).await;

    assert_eq!(count_matching(harness.outputs(), is_send_cert1), 1);
}

/// Withholding starts at an epoch: the certificates of an earlier one are
/// relayed as they are without it.
#[tokio::test]
async fn test_certificates_before_the_withheld_epoch_are_relayed() {
    let mut relaying = ConsensusHarness::new(0).await;
    lock_twice_and_obtain_cert2(&mut relaying).await;

    let mut harness = ConsensusHarness::new(0).await;
    harness
        .consensus
        .withhold_certificates_from(EpochNumber::genesis() + 1);
    lock_twice_and_obtain_cert2(&mut harness).await;

    let relays = |harness: &ConsensusHarness| {
        (
            count_matching(harness.outputs(), is_send_cert1),
            count_matching(harness.outputs(), is_send_cert2),
        )
    };
    let (cert1_relays, cert2_relays) = relays(&harness);
    assert!(cert1_relays > 0 && cert2_relays > 0);
    assert_eq!(relays(&harness), relays(&relaying));
    assert_eq!(
        count_matching(harness.outputs(), is_send_certificate_hint),
        0,
        "a relayed certificate needs no hint"
    );
}

/// A node wants a Cert2 until it holds it or has decided its view, and never
/// one at or below the decide floor.
#[tokio::test]
async fn test_cert2_is_wanted_until_held_or_decided() {
    let wants = |harness: &ConsensusHarness, view| {
        harness
            .consensus
            .wants_cert2(ViewNumber::new(view), EpochNumber::genesis())
    };
    let mut harness = ConsensusHarness::new(0).await;
    assert!(wants(&harness, 1) && wants(&harness, 2));
    assert!(!wants(&harness, 0), "the genesis view is the decide floor");

    lock_twice_and_obtain_cert2(&mut harness).await;

    assert!(!wants(&harness, 2), "the node holds the Cert2 of view 2");
    assert!(!wants(&harness, 1), "view 1 is decided");
    assert!(wants(&harness, 3));
}

/// A node wants a Cert1 until it holds it or has decided its view, and never
/// one at or below the decide floor.
#[tokio::test]
async fn test_cert1_is_wanted_until_held_or_decided() {
    let first = EpochNumber::genesis();
    let wants = |harness: &ConsensusHarness, view, epoch| {
        harness.consensus.wants_cert1(ViewNumber::new(view), epoch)
    };
    let test_data = TestData::new(1).await;
    let mut harness = ConsensusHarness::new(0).await;
    assert!(wants(&harness, 1, first) && wants(&harness, 2, first));
    assert!(!wants(&harness, 0, first), "the genesis view is the floor");

    harness.apply(test_data.views[0].cert1_input()).await;
    assert!(!wants(&harness, 1, first), "the node holds it");
    assert!(wants(&harness, 1, first + 1), "another epoch's is another");

    let mut harness = ConsensusHarness::new(0).await;
    lock_twice_and_obtain_cert2(&mut harness).await;
    assert!(!wants(&harness, 1, first + 1), "view 1 is decided");
    assert!(wants(&harness, 3, first));
}

/// A withheld Cert2 that arrives for a view already decided is not announced,
/// as a relayed one is not relayed: no peer can still need it to decide.
#[tokio::test]
async fn test_withheld_cert2_of_a_decided_view_is_not_announced() {
    let mut harness = ConsensusHarness::new(0).await;
    harness
        .consensus
        .withhold_certificates_from(EpochNumber::genesis());
    let test_data = lock_twice_and_obtain_cert2(&mut harness).await;
    assert!(
        any(harness.outputs(), |o| decides_view(o, 1)),
        "setup: view 1 is decided with the Cert2 of view 2"
    );

    harness.apply(test_data.views[0].cert2_input()).await;

    let announced_cert2s = count_matching(harness.outputs(), |output| {
        matches!(
            output,
            ConsensusOutput::SendCertificateHint(id) if id.kind == CertificateKind::Certificate2
        )
    });
    assert_eq!(announced_cert2s, 1, "only the Cert2 of view 2 is announced");
}

/// A Cert2 arriving long after the node advanced past its view must still
/// decide: view-change GC must not drop the decide inputs of undecided views.
#[tokio::test]
async fn test_late_cert2_decides_after_view_change_gc() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(5).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    // Drive views 1..=4 forward with Cert1 only, so nothing decides.
    for view in &test_data.views[0..4] {
        harness
            .apply_pair(view.proposal_input_consensus(&node_key))
            .await;
        harness.apply(view.block_reconstructed_input()).await;
        harness.apply(view.cert1_input()).await;
    }
    assert!(
        !any(harness.outputs(), is_leaf_decided),
        "no leaf should decide before any cert2 arrives"
    );

    // The view-change GC the coordinator runs as the node advances.
    harness
        .consensus
        .gc(GcScope::Local(test_data.views[3].view_number));

    harness.apply(test_data.views[0].cert2_input()).await;

    assert!(
        any(harness.outputs(), is_leaf_decided),
        "a late cert2 must still decide — GC must not drop the info needed to decide"
    );
}

/// A newer view decides *without* its full ancestor chain (a gap); a late
/// Cert2 for the skipped view must still decide it, without moving the
/// decided watermark backward.
#[tokio::test]
async fn test_gap_fill_decide_of_older_view() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(5).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    // Decide view 4 without ever delivering views 1-3, leaving a gap.
    harness
        .apply_pair(test_data.views[3].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[3].block_reconstructed_input())
        .await;
    harness.apply(test_data.views[3].cert1_input()).await;
    harness.apply(test_data.views[3].cert2_input()).await;

    assert_eq!(
        count_matching(harness.outputs(), is_leaf_decided),
        1,
        "view 4 should decide"
    );
    assert!(
        any(harness.outputs(), |o| decides_view(o, 4)),
        "the first decide should be for view 4"
    );
    assert!(
        !any(harness.outputs(), |o| decides_view(o, 3)),
        "view 3 must not be decided yet — it is a gap"
    );

    // The gap view's proposal was received live before the node advanced past
    // it; its Cert1 and Cert2 arrive late.
    harness.seed_proposals([test_data.views[2].proposal.data.clone()]);
    harness.apply(test_data.views[2].cert1_input()).await;
    harness.apply(test_data.views[2].cert2_input()).await;

    assert!(
        any(harness.outputs(), |o| decides_view(o, 3)),
        "the late cert2 for the gap view (3) must decide it"
    );
    assert_eq!(
        harness.consensus.last_decided_view(),
        test_data.views[3].view_number,
        "a gap-fill decide of an older view must not move the watermark backward"
    );
    assert_eq!(
        count_matching(harness.outputs(), is_send_cert2),
        2,
        "the late cert2 for the still-undecided gap view must be relayed (once for view 4, once \
         for the gap view 3)"
    );
}

/// A Cert2 over a block that was decided as an ancestor of a later one
/// cannot decide it again. It is reported once, for the block's finality
/// proof, and not relayed.
#[tokio::test]
async fn test_late_cert2_for_decided_block_is_reported_once() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    // Views 1 and 2 arrive in full, except for view 1's Cert2.
    for view in &test_data.views[..2] {
        harness
            .apply_pair(view.proposal_input_consensus(&node_key))
            .await;
        harness.apply(view.block_reconstructed_input()).await;
        harness.apply(view.cert1_input()).await;
    }
    harness.apply(test_data.views[1].cert2_input()).await;

    let late_cert2s = |harness: &ConsensusHarness| -> Vec<_> {
        harness
            .outputs()
            .iter()
            .filter_map(|output| match output {
                ConsensusOutput::LateCertificate2(cert2) => Some(cert2.clone()),
                _ => None,
            })
            .collect()
    };
    assert_eq!(
        count_matching(harness.outputs(), is_leaf_decided),
        1,
        "view 2's cert2 decides views 1 and 2 together"
    );
    assert!(
        any(harness.outputs(), |o| decides_view(o, 1)
            && decides_view(o, 2)),
        "view 1 is decided as view 2's ancestor"
    );
    assert_eq!(
        late_cert2s(&harness),
        vec![],
        "a cert2 that decides its block is carried by the decide, not reported as late"
    );
    let relayed = count_matching(harness.outputs(), is_send_cert2);

    // View 1's Cert2 arrives after the decide, twice.
    harness.apply(test_data.views[0].cert2_input()).await;
    harness.apply(test_data.views[0].cert2_input()).await;

    assert_eq!(
        late_cert2s(&harness),
        vec![test_data.views[0].cert2.clone()],
        "the late cert2 is reported exactly once"
    );
    assert_eq!(
        count_matching(harness.outputs(), is_leaf_decided),
        1,
        "a decided view is not decided again"
    );
    assert_eq!(
        count_matching(harness.outputs(), is_send_cert2),
        relayed,
        "a cert2 for a decided view is not relayed"
    );
}

/// Duplicate votes are prevented — only one Vote1 per view.
#[tokio::test]
async fn test_no_duplicate_vote1() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(2).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[0].block_reconstructed_input())
        .await;
    harness.apply(test_data.views[0].cert1_input()).await;

    assert_eq!(
        count_matching(harness.outputs(), is_vote1),
        1,
        "Should only send one Vote1 per view"
    );
}

/// Duplicate votes are prevented — only one Vote2 per view.
#[tokio::test]
async fn test_no_duplicate_vote2() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[0].block_reconstructed_input())
        .await;

    harness
        .apply_pair(test_data.views[1].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[1].block_reconstructed_input())
        .await;
    harness.apply(test_data.views[1].cert1_input()).await;
    harness.apply(test_data.views[1].cert2_input()).await;

    assert_eq!(
        count_matching(harness.outputs(), |o| is_vote2_for_view(o, 2)),
        1,
        "Should only send one Vote2 per view"
    );
}

/// A failed state validation bars the vote1 but keeps the block.
///
/// Validity gates vote1 only, through the absence of a verified state, so the
/// proposal and its share stay held: a later `Certificate1` is quorum evidence
/// that the block passed the application's check elsewhere, and vote2 follows it.
#[tokio::test]
async fn test_state_validation_failed_keeps_proposal() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[0].block_reconstructed_input())
        .await;

    let view = test_data.views[1].view_number;

    // Withhold the harness's own state response, so the failure below is the
    // only verdict this view ever gets.
    harness.defer_state(view);
    harness
        .apply_pair(test_data.views[1].proposal_input_consensus(&node_key))
        .await;

    let proposal: Proposal<TestTypes> = test_data.views[1].proposal.data.clone();
    harness
        .apply(ConsensusInput::StateValidationFailed(StateResponse {
            view,
            commitment: proposal_commitment(&proposal),
            state: Arc::new(
                <TestValidatedState as ValidatedState<TestTypes>>::from_header(
                    &proposal.block_header,
                ),
            ),
            delta: None,
        }))
        .await;

    harness
        .apply(test_data.views[1].block_reconstructed_input())
        .await;
    harness.apply(test_data.views[1].cert1_input()).await;

    assert!(
        !any(harness.outputs(), |o| is_vote1_for_view(o, *view)),
        "Vote1 must not fire for a view whose state validation failed"
    );
    assert!(
        any(harness.outputs(), |o| is_vote2_for_view(o, *view)),
        "Vote2 should still fire: the Cert1 certifies the block this node holds"
    );
}

/// A VID share whose `ns_lens` disagree with the proposal's namespace table is
/// refused at pairing: no `ProposalPaired` persists it or seeds the
/// reconstructor with its common, and the proposal is not processed and gets
/// no vote1. The commitment does not bind `ns_lens`, so this check is what
/// keeps a decided block's stored common honest about its namespace
/// boundaries.
#[tokio::test]
async fn test_vid_share_with_mismatched_ns_lens_is_refused() {
    let test_data = TestData::new(1).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let view = &test_data.views[0];

    // Same total as the table's single namespace, split in two.
    let mut share = view.vid_share_for(&node_key);
    let len = share.common.payload_byte_len();
    share.common.ns_lens = vec![0, len];

    let mut harness = ConsensusHarness::new(0).await;
    harness
        .apply_pair((
            ConsensusInput::Proposal(view.leader_public_key, view.proposal_message()),
            ConsensusInput::VidShare(share),
        ))
        .await;
    assert!(
        !any(harness.outputs(), is_proposal_paired),
        "a mismatched share must not be persisted or seed the reconstructor"
    );
    assert!(
        !any(harness.outputs(), is_request_state),
        "a proposal paired with a mismatched share must not be processed"
    );
    assert!(!any(harness.outputs(), is_vote1));

    // The honest share for the same proposal is processed.
    let mut honest = ConsensusHarness::new(0).await;
    honest
        .apply_pair(view.proposal_input_consensus(&node_key))
        .await;
    assert!(any(honest.outputs(), is_request_state));
}

/// Without Certificate2, no decision is made even with all other data.
#[tokio::test]
async fn test_decide_requires_cert2() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[0].block_reconstructed_input())
        .await;

    harness
        .apply_pair(test_data.views[1].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[1].block_reconstructed_input())
        .await;
    harness.apply(test_data.views[1].cert1_input()).await;
    // No cert2 sent

    assert!(any(harness.outputs(), is_vote2), "Vote2 should still fire");
    assert!(
        !any(harness.outputs(), is_leaf_decided),
        "No decision without Certificate2"
    );
}

/// Vote2 requires BlockReconstructed for the current view.
#[tokio::test]
async fn test_vote2_missing_block_reconstructed() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[0].block_reconstructed_input())
        .await;

    // View 2: proposal + cert1, but NO block_reconstructed for view 2
    harness
        .apply_pair(test_data.views[1].proposal_input_consensus(&node_key))
        .await;
    harness.apply(test_data.views[1].cert1_input()).await;

    assert!(
        !any(harness.outputs(), |o| is_vote2_for_view(o, 2)),
        "Vote2 should not fire without BlockReconstructed"
    );
}

/// BlockReconstructed arriving after cert1 triggers vote2.
#[tokio::test]
async fn test_vote2_block_reconstructed_arrives_late() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[0].block_reconstructed_input())
        .await;

    // View 2: proposal + cert1 first (no block_reconstructed yet)
    harness
        .apply_pair(test_data.views[1].proposal_input_consensus(&node_key))
        .await;
    harness.apply(test_data.views[1].cert1_input()).await;

    // Now send block_reconstructed — should trigger vote2
    harness
        .apply(test_data.views[1].block_reconstructed_input())
        .await;

    assert!(
        any(harness.outputs(), is_vote2),
        "Vote2 should fire when BlockReconstructed arrives late"
    );
}

/// Multi-view chain: consecutive views each get decided when cert2 arrives.
#[tokio::test]
async fn test_multi_view_chain_decide() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(5).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    for view in &test_data.views {
        harness
            .apply_pair(view.proposal_input_consensus(&node_key))
            .await;
        harness.apply(view.block_reconstructed_input()).await;
        harness.apply(view.cert1_input()).await;
        harness.apply(view.cert2_input()).await;
    }

    assert!(count_matching(harness.outputs(), is_leaf_decided) >= 2);
}

/// After a timeout, inputs for the timed-out view are still processed (so
/// the node can decide the leaf via cert2), but vote1 is suppressed.
#[tokio::test]
async fn test_timeout_prevents_vote1_but_allows_vote2() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    // Process view 1 to establish state.
    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[0].block_reconstructed_input())
        .await;
    harness.apply(test_data.views[0].cert1_input()).await;

    let vote1_before = count_matching(harness.outputs(), is_vote1);

    // Timeout view 2 BEFORE the proposal arrives.
    harness
        .apply(ConsensusInput::Timeout(test_data.views[1].view_number))
        .await;
    assert!(
        any(harness.outputs(), is_send_timeout_vote),
        "Timeout should emit timeout vote"
    );

    // Now send the proposal and block reconstruction for view 2.
    // The proposal is still stored (inputs are processed), but vote1 is
    // suppressed because view 2 <= timeout_view.
    harness
        .apply_pair(test_data.views[1].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[1].block_reconstructed_input())
        .await;

    assert_eq!(
        vote1_before,
        count_matching(harness.outputs(), is_vote1),
        "Vote1 should not fire for a timed-out view"
    );

    // Send cert1 for view 2 — still processed, enabling vote2.
    harness.apply(test_data.views[1].cert1_input()).await;

    assert!(
        any(harness.outputs(), is_vote2),
        "Vote2 should still fire for a timed-out view when cert1 arrives"
    );
}

/// Leader sends a proposal for view N+1 after receiving proposal for view N
/// and cert1 for view N.
#[tokio::test]
async fn test_leader_sends_proposal() {
    let test_data = TestData::new(4).await;
    let leader_for_view_2 = test_data.views[1].leader_public_key;
    let leader_index = node_index_for_key(&leader_for_view_2);
    let mut harness = ConsensusHarness::new(leader_index).await;

    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&leader_for_view_2))
        .await;
    harness.apply(test_data.views[0].cert1_input()).await;

    assert!(
        any(harness.outputs(), is_request_block_and_header),
        "Leader should request block and header for the next view"
    );
    assert!(
        any(harness.outputs(), is_proposal),
        "Leader should send a proposal when it has cert1, header, block, and vid_disperse"
    );
}

/// Whether a node locked at view 3 decides view 2, and whether it votes1 there,
/// when view 2's proposal and certificates arrive after the lock moved.
async fn proposal_behind_the_lock(
    lock: hotshot_types::message::UpgradeLock<TestTypes>,
) -> (bool, bool) {
    let test_data = TestData::new(3).await;
    let mut harness = ConsensusHarness::new_with_upgrade_lock(0, 10, lock).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    let later = &test_data.views[2];
    harness
        .apply_pair(later.proposal_input_consensus(&node_key))
        .await;
    harness.apply(later.block_reconstructed_input()).await;
    harness.apply(later.cert1_input()).await;
    assert_eq!(
        harness.consensus.lock_view().map(|lock| lock.view),
        Some(ViewNumber::new(3)),
        "setup: the node is locked at view 3"
    );

    let earlier = &test_data.views[1];
    harness
        .apply_pair(earlier.proposal_input_consensus(&node_key))
        .await;
    harness.apply(earlier.block_reconstructed_input()).await;
    harness.apply(earlier.cert1_input()).await;
    harness.apply(earlier.cert2_input()).await;
    (
        any(harness.outputs(), |o| decides_view(o, 2)),
        any(harness.outputs(), |o| is_vote1_for_view(o, 2)),
    )
}

/// Under the certificate rule a proposal behind the lock is kept and decided by
/// its `Certificate2`, with no vote1. Before it, the proposal is not wanted, as
/// it fails `is_safe`.
#[tokio::test]
async fn test_proposal_behind_the_lock_is_decided_under_the_certificate_rule() {
    assert_eq!(
        proposal_behind_the_lock(test_timeout_epoch_lock()).await,
        (true, false),
        "under the certificate rule: decided, no vote1"
    );
    let before = hotshot_types::message::UpgradeLock::new(versions::Upgrade::trivial(
        versions::NEW_PROTOCOL_VERSION,
    ));
    assert_eq!(
        proposal_behind_the_lock(before).await,
        (false, false),
        "before the certificate rule: not wanted"
    );
}

/// A leader that times its view out before its header is built does not
/// propose in that view once the header arrives, at the version whose timeout
/// votes sign their lock.
#[tokio::test]
async fn test_leader_does_not_propose_in_a_view_it_timed_out() {
    let test_data = TestData::new(4).await;
    let leader_for_view_2 = test_data.views[1].leader_public_key;
    let leader_index = node_index_for_key(&leader_for_view_2);
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(leader_index, 10, test_timeout_epoch_lock()).await;
    harness.defer_header(ViewNumber::new(2));

    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&leader_for_view_2))
        .await;
    harness.apply(test_data.views[0].cert1_input()).await;
    assert!(
        any(harness.outputs(), is_request_block_and_header),
        "setup: the leader asks for its header"
    );

    harness
        .apply(ConsensusInput::Timeout(ViewNumber::new(2)))
        .await;
    harness.release_header(ViewNumber::new(2)).await;
    assert!(
        !any(harness.outputs(), is_proposal),
        "no proposal for a view the leader timed out"
    );
}

/// A node at 0.7 that has seen view 1's proposal and payload, with the
/// confirmations named by `defer` withheld.
async fn node_at_view_one(
    test_data: &TestData,
    defer: impl FnOnce(&mut ConsensusHarness),
) -> ConsensusHarness {
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, 10, test_timeout_epoch_lock()).await;
    defer(&mut harness);
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[0].block_reconstructed_input())
        .await;
    harness
}

/// A vote2 that waits for its lock to be stored is not sent once the node has
/// timed out a later view: a node's timeout vote comes after every vote2 it casts
/// at that view or an earlier one.
#[tokio::test]
async fn test_vote2_waiting_on_storage_is_not_sent_after_a_timeout() {
    let test_data = TestData::new(3).await;
    let mut harness = node_at_view_one(&test_data, |h| h.defer_lock(ViewNumber::new(1))).await;
    harness.apply(test_data.views[0].cert1_input()).await;
    assert!(
        !any(harness.outputs(), |o| is_vote2_for_view(o, 1)),
        "setup: the vote2 waits for its lock to be stored"
    );

    harness
        .apply(ConsensusInput::Timeout(ViewNumber::new(2)))
        .await;
    assert!(
        any(harness.outputs(), is_send_timeout_vote),
        "setup: the node times view 2 out"
    );
    harness.release_lock(ViewNumber::new(1)).await;
    assert!(
        !any(harness.outputs(), |o| is_vote2_for_view(o, 1)),
        "no vote2 at a view no later than one timed out"
    );
}

/// A vote1 that waits for its action to be stored is not sent once the node has
/// timed its view out. The specification permits it, but no longer owes it.
#[tokio::test]
async fn test_vote1_waiting_on_storage_is_not_sent_after_a_timeout() {
    let test_data = TestData::new(3).await;
    let mut harness = node_at_view_one(&test_data, |h| {
        h.defer_action(ViewNumber::new(1), ActionKind::Vote)
    })
    .await;
    assert!(
        !any(harness.outputs(), |o| is_vote1_for_view(o, 1)),
        "setup: the vote1 waits for its action to be stored"
    );

    harness
        .apply(ConsensusInput::Timeout(ViewNumber::new(1)))
        .await;
    harness
        .release_action(ViewNumber::new(1), ActionKind::Vote)
        .await;
    assert!(
        !any(harness.outputs(), |o| is_vote1_for_view(o, 1)),
        "no vote1 in a view timed out"
    );
}

/// A vote2 that waits for its lock to be stored, when the view's `Certificate2`
/// arrives meanwhile: the block is decided, and the vote2 is not sent. The
/// specification permits it, but no longer owes it.
#[tokio::test]
async fn test_cert2_while_vote2_waits_on_storage_decides_without_it() {
    let test_data = TestData::new(3).await;
    let mut harness = node_at_view_one(&test_data, |h| h.defer_lock(ViewNumber::new(1))).await;
    harness.apply(test_data.views[0].cert1_input()).await;
    harness.apply(test_data.views[0].cert2_input()).await;
    assert!(
        any(harness.outputs(), |o| decides_view(o, 1)),
        "the Certificate2 decides the block while the vote2 waits"
    );
    harness.release_lock(ViewNumber::new(1)).await;
    assert!(
        !any(harness.outputs(), |o| is_vote2_for_view(o, 1)),
        "no vote2 once the view is committed"
    );
}

/// A proposal that waits for its action to be stored is not sent once the
/// leader has timed its view out, as none is made after the timeout.
#[tokio::test]
async fn test_proposal_waiting_on_storage_is_not_sent_after_a_timeout() {
    let test_data = TestData::new(4).await;
    let leader_for_view_2 = test_data.views[1].leader_public_key;
    let leader_index = node_index_for_key(&leader_for_view_2);
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(leader_index, 10, test_timeout_epoch_lock()).await;
    harness.defer_action(ViewNumber::new(2), ActionKind::Propose);

    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&leader_for_view_2))
        .await;
    harness.apply(test_data.views[0].cert1_input()).await;
    assert!(
        !any(harness.outputs(), is_proposal),
        "setup: the proposal waits for its action to be stored"
    );

    harness
        .apply(ConsensusInput::Timeout(ViewNumber::new(2)))
        .await;
    harness
        .release_action(ViewNumber::new(2), ActionKind::Propose)
        .await;
    assert!(
        !any(harness.outputs(), is_proposal),
        "no proposal for a view the leader timed out"
    );
}

/// A leader proposes no block whose parent certificate is at the proposal's own
/// view.
///
/// The leader of view 2 enters it on a timeout certificate, so it builds on its
/// lock. Before its header arrives, a view-2 block under its own key, which it does
/// not remember proposing, as after a restart, is certified and moves its lock to
/// view 2. That lock cannot be the parent of a block at view 2.
#[tokio::test]
async fn test_leader_never_proposes_on_a_certificate_of_its_own_view() {
    let test_data = TestData::new(3).await;
    let leader_for_view_2 = test_data.views[1].leader_public_key;
    let leader_index = node_index_for_key(&leader_for_view_2);
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(leader_index, 10, test_timeout_epoch_lock()).await;
    let genesis_leaf = harness.consensus.last_decided_leaf().clone();
    harness.consensus.seed_parent(
        build_genesis_cert1(&genesis_leaf),
        build_genesis_proposal(&genesis_leaf),
        std::iter::empty(),
    );
    harness.defer_header(ViewNumber::new(2));
    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&leader_for_view_2))
        .await;
    harness
        .apply(test_data.views[0].block_reconstructed_input())
        .await;
    let epoch = EpochNumber::genesis();
    let membership = harness
        .membership_coordinator
        .membership_for_epoch(epoch)
        .expect("the genesis epoch resolves");
    let timed_out = &test_data.views[0];
    harness
        .apply(ConsensusInput::TimeoutCertificate(ValidCert::new(
            build_timeout_cert3(
                timed_out.view_number,
                epoch,
                &membership,
                &timed_out.leader_public_key,
                &timed_out.leader_private_key,
            ),
            epoch,
        )))
        .await;

    harness
        .apply_pair(test_data.views[1].proposal_input_consensus(&leader_for_view_2))
        .await;
    harness
        .apply(test_data.views[1].block_reconstructed_input())
        .await;
    harness.apply(test_data.views[0].cert1_input()).await;
    harness.apply(test_data.views[1].cert1_input()).await;
    harness.release_header(ViewNumber::new(2)).await;

    let parents: Vec<_> = harness
        .outputs()
        .iter()
        .filter_map(|o| match o {
            ConsensusOutput::SendProposal(p) => {
                Some((p.data.view_number, p.data.justify_qc.view_number()))
            },
            _ => None,
        })
        .collect();
    assert!(
        parents.iter().all(|(view, parent)| parent < view),
        "every proposal's parent is at an earlier view: {parents:?}"
    );
}

/// A timeout certificate of the next epoch for `timed_out`, locked on `lock`,
/// which moves a node to that epoch without moving it past the view after.
fn next_epoch_timeout_cert(
    harness: &ConsensusHarness,
    timed_out: ViewNumber,
    lock: Option<Certificate1<TestTypes>>,
) -> ConsensusInput<TestTypes> {
    let ahead = EpochNumber::genesis() + 2;
    harness
        .membership_coordinator
        .membership()
        .register_epoch(ahead, [0u8; 32]);
    let membership = harness
        .membership_coordinator
        .membership_for_epoch(ahead)
        .expect("the epoch resolves");
    let tc = build_timeout_cert3_with_lock(timed_out, ahead, lock, &membership);
    ConsensusInput::TimeoutCertificate(ValidCert::new(TimeoutEvidence::V3(tc), ahead))
}

/// A proposal that waits for its action to be stored is not sent once the
/// leader has moved to a later epoch: a node proposes for no epoch earlier than
/// its own.
#[tokio::test]
async fn test_proposal_waiting_on_storage_is_not_sent_after_an_epoch_change() {
    let test_data = TestData::new(4).await;
    let leader_for_view_2 = test_data.views[1].leader_public_key;
    let leader_index = node_index_for_key(&leader_for_view_2);
    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(leader_index, 10, test_timeout_epoch_lock()).await;
    harness.defer_action(ViewNumber::new(2), ActionKind::Propose);
    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&leader_for_view_2))
        .await;
    harness.apply(test_data.views[0].cert1_input()).await;
    assert!(
        !any(harness.outputs(), is_proposal),
        "setup: the proposal waits for its action to be stored"
    );

    let tc = next_epoch_timeout_cert(
        &harness,
        ViewNumber::new(1),
        Some(test_data.views[0].cert1.clone()),
    );
    harness.apply(tc).await;
    assert_eq!(
        harness.consensus.current_epoch(),
        EpochNumber::genesis() + 2,
        "setup: the leader is in the next epoch, still in view 2"
    );
    harness
        .release_action(ViewNumber::new(2), ActionKind::Propose)
        .await;
    assert!(
        !any(harness.outputs(), is_proposal),
        "no proposal of an epoch the leader has left"
    );
}

/// A vote1 that waits for its action to be stored is not sent once the node
/// has moved to a later epoch.
#[tokio::test]
async fn test_vote1_waiting_on_storage_is_not_sent_after_an_epoch_change() {
    let test_data = TestData::new(3).await;
    let mut harness = node_at_view_one(&test_data, |h| {
        h.defer_action(ViewNumber::new(1), ActionKind::Vote)
    })
    .await;
    assert!(
        !any(harness.outputs(), |o| is_vote1_for_view(o, 1)),
        "setup: the vote1 waits for its action to be stored"
    );

    let tc = next_epoch_timeout_cert(&harness, ViewNumber::genesis(), None);
    harness.apply(tc).await;
    assert_eq!(
        harness.consensus.current_epoch(),
        EpochNumber::genesis() + 2,
        "setup: the node is in the next epoch, still in view 1"
    );
    harness
        .release_action(ViewNumber::new(1), ActionKind::Vote)
        .await;
    assert!(
        !any(harness.outputs(), |o| is_vote1_for_view(o, 1)),
        "no vote1 of an epoch the node has left"
    );
}

/// A fetched proposal gets its state validated like a gossiped one.
#[tokio::test]
async fn test_fetched_proposal_requests_state() {
    let test_data = TestData::new(2).await;
    let mut harness = ConsensusHarness::new(0).await;

    harness
        .apply(ConsensusInput::FetchedProposal(
            test_data.views[0].proposal_message(),
        ))
        .await;

    assert!(
        any(harness.outputs(), |o| matches!(
            o,
            ConsensusOutput::RequestState(r)
                if r.view == ViewNumber::new(1) && r.payload_size.is_none()
        )),
        "state validation must be requested for a fetched proposal, with the payload size unknown"
    );
}

/// Regression: a Cert2 for a view whose proposal arrived live but whose VID
/// share did not must adopt the parked proposal instead of refetching it.
#[tokio::test]
async fn test_cert2_adopts_unpaired_live_proposal() {
    let test_data = TestData::new(2).await;
    let mut harness = ConsensusHarness::new(0).await;
    let tv = &test_data.views[0];

    harness
        .apply(ConsensusInput::Proposal(
            tv.leader_public_key,
            tv.proposal_message(),
        ))
        .await;
    // Cert1 moves the node on, and the coordinator GCs on that view change,
    // before the cert2 forms.
    harness.apply(tv.cert1_input()).await;
    harness.consensus.gc(GcScope::Local(ViewNumber::new(2)));
    harness.apply(tv.cert2_input()).await;

    assert!(
        !any(harness.outputs(), |o| matches!(
            o,
            ConsensusOutput::RequestMissingProposal { view, .. } if *view == ViewNumber::new(1)
        )),
        "a parked live proposal must not be refetched"
    );
    assert!(
        any(harness.outputs(), |o| matches!(
            o,
            ConsensusOutput::RequestState(r)
                if r.view == ViewNumber::new(1) && r.payload_size.is_none()
        )),
        "the parked proposal must be state-validated without a payload size"
    );
}

/// Regression: a live proposal whose parent arrived live without its VID
/// share must adopt the parked parent instead of refetching it.
#[tokio::test]
async fn test_live_proposal_adopts_unpaired_parent() {
    let test_data = TestData::new(2).await;
    let mut harness = ConsensusHarness::new(0).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let parent = &test_data.views[0];

    harness
        .apply(ConsensusInput::Proposal(
            parent.leader_public_key,
            parent.proposal_message(),
        ))
        .await;
    // The node has advanced, and the coordinator GC'd, by the time the child
    // arrives.
    harness.apply(parent.cert1_input()).await;
    harness.consensus.gc(GcScope::Local(ViewNumber::new(2)));
    harness
        .apply_pair(test_data.views[1].proposal_input_consensus(&node_key))
        .await;

    assert!(
        !any(harness.outputs(), |o| matches!(
            o,
            ConsensusOutput::RequestMissingProposal { view, .. } if *view == ViewNumber::new(1)
        )),
        "a parked live parent must not be refetched"
    );
    assert!(
        any(harness.outputs(), |o| matches!(
            o,
            ConsensusOutput::RequestState(r)
                if r.view == ViewNumber::new(1) && r.payload_size.is_none()
        )),
        "the parked parent must be state-validated without a payload size"
    );
}

/// A Cert2 for the tip of a run of parked proposals adopts the whole run,
/// oldest first, and fetches only the parent nothing parked can supply.
#[tokio::test]
async fn test_cert2_adopts_chain_of_parked_proposals() {
    let test_data = TestData::new(4).await;
    let mut harness = ConsensusHarness::new(0).await;
    // Views 2, 3 and 4 arrive without shares; view 1 never arrives.
    for tv in &test_data.views[1..] {
        harness
            .apply(ConsensusInput::Proposal(
                tv.leader_public_key,
                tv.proposal_message(),
            ))
            .await;
    }
    harness.apply(test_data.views[3].cert2_input()).await;

    let requested: Vec<u64> = harness
        .outputs()
        .iter()
        .filter_map(|o| match o {
            ConsensusOutput::RequestState(r) if r.payload_size.is_none() => Some(*r.view),
            _ => None,
        })
        .collect();
    assert_eq!(
        requested,
        vec![2, 3, 4],
        "the parked run must be adopted oldest first, each without a payload size"
    );
    let root_parent = proposal_commitment(&test_data.views[0].proposal.data);
    assert_eq!(
        count_matching(harness.outputs(), |o| matches!(
            o,
            ConsensusOutput::RequestMissingProposal { .. }
        )),
        1,
        "only the missing root parent is fetched"
    );
    assert!(
        any(harness.outputs(), |o| matches!(
            o,
            ConsensusOutput::RequestMissingProposal { view, leaf_commit }
                if *view == ViewNumber::new(1) && *leaf_commit == root_parent
        )),
        "the fetch is for the root's parent"
    );
}

/// A parked proposal is adopted only when it is the leaf the certificate
/// names; a Cert2 for another leaf at that view must still fetch.
#[tokio::test]
async fn test_cert2_for_other_leaf_does_not_adopt_parked_proposal() {
    let test_data = TestData::new(2).await;
    let mut harness = ConsensusHarness::new(0).await;
    let tv = &test_data.views[0];
    let other_leaf = proposal_commitment(&test_data.views[1].proposal.data);

    harness
        .apply(ConsensusInput::Proposal(
            tv.leader_public_key,
            tv.proposal_message(),
        ))
        .await;
    let mut cert2 = tv.cert2.clone();
    cert2.data.leaf_commit = other_leaf;
    harness
        .apply(ConsensusInput::Certificate2(ValidCert::new(
            cert2,
            tv.epoch_number,
        )))
        .await;

    assert!(
        any(harness.outputs(), |o| matches!(
            o,
            ConsensusOutput::RequestMissingProposal { view, leaf_commit }
                if *view == ViewNumber::new(1) && *leaf_commit == other_leaf
        )),
        "the certified leaf must be fetched"
    );
    assert!(
        !any(harness.outputs(), |o| matches!(
            o,
            ConsensusOutput::RequestState(r) if r.view == ViewNumber::new(1)
        )),
        "the uncertified parked proposal must not be adopted"
    );
}

/// Regression: a leader whose parent arrived via fetch could not propose.
#[tokio::test]
async fn test_leader_proposes_off_fetched_parent() {
    let test_data = TestData::new(3).await;
    let leader_for_view_2 = test_data.views[1].leader_public_key;
    let leader_index = node_index_for_key(&leader_for_view_2);
    let mut harness = ConsensusHarness::new(leader_index).await;

    harness
        .apply(ConsensusInput::FetchedProposal(
            test_data.views[0].proposal_message(),
        ))
        .await;
    harness.apply(test_data.views[0].cert1_input()).await;

    assert!(
        any(harness.outputs(), is_request_block_and_header),
        "leader must request block and header off a fetched parent"
    );
    assert!(
        any(harness.outputs(), |o| is_proposal_for_view(o, 2)),
        "leader must propose once the fetched parent's cert1 forms"
    );
}

/// Regression: `maybe_propose` must refuse to propose when
/// `self.proposals[parent_view]` has drifted from
/// `parent_cert.data.leaf_commit`.
///
/// `self.proposals` is keyed by view and can be overwritten (e.g. byzantine
/// leader sends two safe proposals at the same view, the cert formed for the
/// first but a later overwrite landed in the proposals map). In that case the
/// canonical header was built off the cert's leaf — but if `maybe_propose`
/// derived the header lookup key from `self.proposals[parent_view]`, it could
/// pick up a header built for a different parent (same view, different
/// height) and emit a proposal whose `justify_qc` says height `h` but whose
/// own `block_header` says height `h+2`, exactly matching the
/// `Invalid Height: parent_height=X, proposal_height=X+2` production error.
#[tokio::test]
async fn test_propose_refuses_when_stored_proposal_differs_from_cert() {
    let test_data = TestData::new(4).await;
    let leader_for_view_2 = test_data.views[1].leader_public_key;
    let leader_index = node_index_for_key(&leader_for_view_2);
    let mut harness = ConsensusHarness::new(leader_index).await;

    // Standard happy-path setup through view 1: receive proposal, which
    // triggers RequestBlockAndHeader for view 2 (auto-built by the harness
    // against the canonical view-1 proposal as parent).
    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&leader_for_view_2))
        .await;

    // Sanity: header for view 2 has been built off the canonical view-1
    // parent. Without the fix and with `proposals[1]` overwritten below, the
    // header lookup would still find a header (the canonical one) keyed by
    // a different commitment than what `maybe_propose` would compute — so
    // either we'd lose the header (silent stall) or worse, find a header
    // we built for the byzantine parent. The check guards both.

    // Inject a synthetic "byzantine" proposal at view 1 — same view but a
    // different leaf commit (taken from view 2's proposal, with its view
    // number rewritten to 1). This simulates the case where a second safe
    // proposal at view 1 overwrites `self.proposals[1]` after the cert had
    // already formed for the first.
    let mut byzantine = test_data.views[1].proposal.data.clone();
    byzantine.view_number = test_data.views[0].view_number;
    let canonical_commit = proposal_commitment(&test_data.views[0].proposal.data);
    let byzantine_commit = proposal_commitment(&byzantine);
    assert_ne!(
        canonical_commit, byzantine_commit,
        "test setup: byzantine proposal must have a different leaf commit"
    );
    harness.force_set_proposal(test_data.views[0].view_number, byzantine.clone());

    // Plant a header keyed by the byzantine commit at view 2. Without this
    // step, even the buggy code would silently fail to find a header and
    // return early — so the test wouldn't differentiate the fix from the
    // bug. With this header present, the buggy code WOULD look it up
    // (via `proposal_commitment(proposals[1]) = byzantine_commit`), find
    // it, and emit a wrong-height proposal. The fix's commitment check
    // catches the mismatch before the lookup.
    let mock = MockBlock::new();
    let byzantine_parent_leaf: Leaf2<TestTypes> = byzantine.into();
    let byzantine_built_header = TestBlockHeader::new(
        &byzantine_parent_leaf,
        VidCommitment::V2(mock.payload_commitment),
        mock.builder_commitment,
        mock.metadata,
        TEST_VERSIONS.test.base,
    );
    harness
        .apply(ConsensusInput::HeaderCreated(
            test_data.views[1].view_number,
            byzantine_commit,
            byzantine_built_header,
        ))
        .await;

    // cert1 for view 1 (over the canonical proposal) — this is what
    // `maybe_propose(view=2)` will use as `parent_cert`. Its leaf_commit no
    // longer matches `proposals[1]`.
    harness.apply(test_data.views[0].cert1_input()).await;

    assert!(
        !any(harness.outputs(), is_proposal),
        "Leader must NOT propose when proposals[parent_view] disagrees with \
         parent_cert.leaf_commit"
    );
}

/// Leader sends a proposal after a timeout using the locked cert and
/// view change evidence.
#[tokio::test]
async fn test_leader_proposes_after_timeout() {
    let test_data = TestData::new(5).await;
    let leader_for_view_3 = test_data.views[2].leader_public_key;
    let leader_index = node_index_for_key(&leader_for_view_3);
    let mut harness = ConsensusHarness::new(leader_index).await;

    // Build up locked_cert: process view 1 so cert1 sets locked_cert
    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&leader_for_view_3))
        .await;
    harness
        .apply(test_data.views[0].block_reconstructed_input())
        .await;
    harness.apply(test_data.views[0].cert1_input()).await;

    // Now send timeout cert for view 2 — triggers proposal for view 3
    harness.apply(test_data.views[1].timeout_cert_input()).await;

    assert!(
        any(harness.outputs(), is_send_timeout_cert),
        "Timeout certificate should be forwarded"
    );
    assert!(
        any(harness.outputs(), is_request_block_and_header),
        "Leader should request block and header after timeout"
    );
    assert!(
        any(harness.outputs(), is_proposal),
        "Leader should send proposal with timeout view change evidence"
    );
}

/// A timeout-backed proposal chains only from the locked cert, never from a
/// Cert1 of the timed-out view.
#[tokio::test]
async fn test_timeout_proposal_chains_from_lock_not_timed_out_cert1() {
    let test_data = TestData::new(5).await;
    let leader_for_view_3 = test_data.views[2].leader_public_key;
    let leader_index = node_index_for_key(&leader_for_view_3);
    let mut harness = ConsensusHarness::new(leader_index).await;

    // Lock on cert1(1).
    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&leader_for_view_3))
        .await;
    harness
        .apply(test_data.views[0].block_reconstructed_input())
        .await;
    harness.apply(test_data.views[0].cert1_input()).await;

    // View 2 arrives via fetch and its block is never reconstructed, so the
    // lock stays at 1. Bypass the harness so the header request off view 2
    // stays unanswered and the leader cannot propose view 3 from cert1(2).
    let mut fetched = Outbox::new();
    harness.consensus.apply(
        ConsensusInput::FetchedProposal(test_data.views[1].proposal_message()),
        &mut fetched,
    );
    harness.apply(test_data.views[1].cert1_input()).await;
    assert!(
        harness
            .consensus
            .cert1_at(ViewNumber::new(2))
            .is_some_and(
                |_| harness.consensus.lock_view().map(|lock| lock.view) == Some(ViewNumber::new(1))
            ),
        "setup: cert1(2) must be held while the lock stays at view 1"
    );
    assert!(
        !any(harness.outputs(), |o| is_proposal_for_view(o, 3)),
        "no header for a view-2 parent yet, so view 3 must not be proposed"
    );

    harness.apply(test_data.views[1].timeout_cert_input()).await;

    let justify_views: Vec<u64> = harness
        .outputs()
        .iter()
        .filter_map(|output| match output {
            ConsensusOutput::SendProposal(p) if *p.data.view_number == 3 => {
                Some(*p.data.justify_qc.view_number)
            },
            _ => None,
        })
        .collect();
    assert_eq!(
        justify_views,
        vec![1],
        "timeout-backed proposal must chain from the locked cert1(1), not the timed-out view's \
         cert1(2)"
    );
}

/// A node casts at most one vote1 in a view, even after it has left the view.
///
/// The node votes for view 1's proposal. A timeout certificate for view 1
/// reaches it before its own timer fires, so it moves to view 2 and prunes what
/// lies behind, as the coordinator does. A second proposal for view 1 then
/// arrives, another block under the next epoch, together with a share for it.
/// At an epoch boundary two leaders, one from each epoch, lead the same view.
/// The node must not vote again: a second vote1 also replaces the record of the
/// branch the first endorsed, which is what keeps it from a vote2 in a view
/// that branch skipped.
#[tokio::test]
async fn test_node_votes_once_in_a_view_it_has_left() {
    // Tests behaviour before 0.7.
    crate::helpers::pin_test_version(versions::NEW_PROTOCOL_VERSION);
    let test_data = TestData::new(2).await;
    let view = &test_data.views[0];
    let node_index = 0;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], node_index).0;
    let mut harness = ConsensusHarness::new(node_index).await;

    harness
        .apply_pair(view.proposal_input_consensus(&node_key))
        .await;
    assert_eq!(
        count_matching(harness.outputs(), |o| is_vote1_for_view(o, 1)),
        1,
        "setup: the node votes for view 1's proposal"
    );

    // View 1 times out elsewhere. The certificate moves the node into view 2
    // before its own timer fires, and the coordinator prunes on both outputs.
    harness.apply(view.timeout_cert_input()).await;
    assert_eq!(harness.consensus.current_view(), ViewNumber::new(2));
    harness.consensus.gc(GcScope::Local(ViewNumber::new(2)));
    harness.consensus.gc(GcScope::Timeout(ViewNumber::new(1)));

    // Another block for view 1 under the next epoch, with a share paired to it.
    let next_epoch = view.epoch_number + 1;
    let mut rival = view.proposal.data.clone();
    rival.epoch = next_epoch;
    let rival_payload = VidCommitment2::default();
    rival.block_header.payload_commitment = VidCommitment::V2(rival_payload);
    let signature = <BLSPubKey as SignatureKey>::sign(
        &view.leader_private_key,
        proposal_commitment(&rival).as_ref(),
        SchemeId::Bls,
    )
    .expect("sign the rival proposal");
    let mut rival_share = view.vid_share_for(&node_key);
    rival_share.epoch = Some(next_epoch);
    rival_share.target_epoch = Some(next_epoch);
    rival_share.payload_commitment = rival_payload;
    harness
        .apply_pair((
            ConsensusInput::Proposal(
                view.leader_public_key,
                ProposalMessage::validated(SignedProposal::new(rival, signature)),
            ),
            ConsensusInput::VidShare(rival_share),
        ))
        .await;

    let voted: Vec<_> = harness
        .outputs()
        .iter()
        .filter_map(|output| match output {
            ConsensusOutput::SendVote1(v) if *v.view_number() == 1 => Some(v.vote.data.leaf_commit),
            _ => None,
        })
        .collect();
    assert_eq!(
        voted,
        vec![proposal_commitment(&view.proposal.data)],
        "the node must not vote1 in view 1 a second time"
    );
}

/// Non-leader node does NOT send a proposal.
#[tokio::test]
async fn test_non_leader_does_not_propose() {
    let test_data = TestData::new(4).await;
    let leader_for_view_2 = test_data.views[1].leader_public_key;
    let leader_index = node_index_for_key(&leader_for_view_2);
    let non_leader_index = if leader_index == 0 { 1 } else { 0 };
    let non_leader_key = BLSPubKey::generated_from_seed_indexed([0; 32], non_leader_index).0;
    let mut harness = ConsensusHarness::new(non_leader_index).await;

    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&non_leader_key))
        .await;
    harness.apply(test_data.views[0].cert1_input()).await;

    assert!(
        !any(harness.outputs(), is_proposal),
        "Non-leader should NOT send a proposal"
    );
}

/// After advancing the lock, a proposal whose justify_qc references a view
/// below the locked QC (and with a different commitment) is rejected by the
/// safety rule, preventing vote1.
#[tokio::test]
async fn test_safety_rejects_proposal_below_lock() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(4).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    // Process view 1 fully: proposal + block_reconstructed + cert1 → locked_qc = view 1
    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[0].block_reconstructed_input())
        .await;
    harness.apply(test_data.views[0].cert1_input()).await;

    // Process view 2 fully → locked_qc = view 2
    harness
        .apply_pair(test_data.views[1].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[1].block_reconstructed_input())
        .await;
    harness.apply(test_data.views[1].cert1_input()).await;

    let state_requests_before = count_matching(harness.outputs(), is_request_state);

    // Re-send view 1's proposal. Its justify_qc references genesis (view 0),
    // while locked_qc is at view 2.
    // Liveness: 0 > 2 = false
    // Safety:   genesis commitment != cert1(view 2) commitment = false
    // → Proposal rejected by is_safe, no RequestState emitted.
    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;

    let state_requests_after = count_matching(harness.outputs(), is_request_state);

    assert_eq!(
        state_requests_before, state_requests_after,
        "Proposal below lock should be rejected — no new RequestState"
    );
}

/// After receiving a timeout certificate, new proposals for higher views are
/// accepted and voted on — demonstrating the protocol continues.
#[tokio::test]
async fn test_vote_after_timeout_cert() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(5).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    // Process view 1 fully → locked_qc = view 1
    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[0].block_reconstructed_input())
        .await;
    harness.apply(test_data.views[0].cert1_input()).await;

    // Process view 2 proposal + block_reconstructed (need parent data for view 3)
    harness
        .apply_pair(test_data.views[1].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[1].block_reconstructed_input())
        .await;

    harness
        .apply(ConsensusInput::Timeout(test_data.views[1].view_number))
        .await;
    assert!(
        any(harness.outputs(), is_send_timeout_vote),
        "Timeout should emit timeout vote"
    );

    // Receive timeout cert for view 2 → view advances to 3. This node voted for
    // view 2, which the nodes still there count, so it does not send it on.
    harness.apply(test_data.views[1].timeout_cert_input()).await;
    assert!(
        !any(harness.outputs(), is_send_timeout_cert),
        "a timeout certificate for a view this node voted in is not sent on"
    );

    let vote1_before = count_matching(harness.outputs(), is_vote1);

    // Process proposal for view 3. Its justify_qc is at view 2, which is
    // >= locked_qc at view 1 (liveness passes). Parent data for view 2 exists.
    harness
        .apply_pair(test_data.views[2].proposal_input_consensus(&node_key))
        .await;

    assert!(
        count_matching(harness.outputs(), is_vote1) > vote1_before,
        "Vote1 should fire for proposal after timeout certificate"
    );
}

/// A timeout certificate that takes a node out of a view it has not voted in
/// is sent on to every node: the nodes still in the view lack its vote, and may
/// be one short of a certificate of their own.
#[tokio::test]
async fn test_timeout_cert_sent_on_without_own_vote() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[0].block_reconstructed_input())
        .await;
    harness.apply(test_data.views[0].cert1_input()).await;
    harness
        .apply_pair(test_data.views[1].proposal_input_consensus(&node_key))
        .await;

    harness.apply(test_data.views[1].timeout_cert_input()).await;
    assert!(
        !any(harness.outputs(), is_send_timeout_vote),
        "setup: the node did not time view 2 out"
    );
    assert!(
        any(harness.outputs(), is_send_timeout_cert),
        "a timeout certificate that took the node out of view 2 without its vote is sent on"
    );
}

/// After a timeout certificate advances the view, a proposal whose
/// justify_qc references a view below the lock is rejected by the
/// safety rule. This simulates a leader with a stale lock proposing
/// after a timeout — the replica's higher lock prevents voting.
///
/// The proposal's view (3) passes the stale filter (timeout_view is 0
/// because no local Timeout fired), but is_safe rejects it because
/// justify_qc.view (2) < locked_qc.view (3) and the commitments differ.
#[tokio::test]
async fn test_no_vote_after_timeout_for_proposal_below_lock() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(6).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    // Process views 1-3 fully → locked_qc = cert1 for view 3
    for view in &test_data.views[..3] {
        harness
            .apply_pair(view.proposal_input_consensus(&node_key))
            .await;
        harness.apply(view.block_reconstructed_input()).await;
        harness.apply(view.cert1_input()).await;
    }

    // Receive timeout cert for view 3 → view advances to 4.
    // No local Timeout fires, so timeout_view stays at 0 and proposals
    // are filtered only by the safety rule, not the stale filter.
    harness.apply(test_data.views[2].timeout_cert_input()).await;

    let vote1_count = count_matching(harness.outputs(), is_vote1);

    // Re-send view 3's proposal. Its justify_qc is cert1 for view 2.
    // Stale filter: view 3 > timeout_view (0) → passes.
    // Safety:  justify_qc.view (2) > locked_qc.view (3) → false (liveness fails)
    //          justify_qc commitment ≠ locked_qc commitment → false (safety fails)
    // → Proposal rejected by is_safe.
    harness
        .apply_pair(test_data.views[2].proposal_input_consensus(&node_key))
        .await;

    assert_eq!(
        count_matching(harness.outputs(), is_vote1),
        vote1_count,
        "No new Vote1 — proposal with justify_qc below lock rejected by safety rule"
    );
}

/// Cert2 for a view that is already decided is ignored.
#[tokio::test]
async fn test_decide_not_repeated_for_same_view() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    // Full round for view 2
    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[0].block_reconstructed_input())
        .await;
    harness
        .apply_pair(test_data.views[1].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[1].block_reconstructed_input())
        .await;
    harness.apply(test_data.views[1].cert1_input()).await;
    harness.apply(test_data.views[1].cert2_input()).await;

    // Send cert2 again for same view — should not produce another decide
    harness.apply(test_data.views[1].cert2_input()).await;

    assert_eq!(1, count_matching(harness.outputs(), is_leaf_decided));
}

/// Regression: after restarting from a persisted decided anchor, the first
/// decide must not re-decide the anchor leaf. The `maybe_decide` chain-walk
/// follows `justify_qc` back while `parent_view > last_decided_view`; if a
/// restart leaves `last_decided_view` at genesis instead of the anchor view,
/// the walk re-includes the anchor — which production logs as a spurious
/// "duplicate decided leaf" warning the first decide after every restart.
#[tokio::test]
async fn test_restart_does_not_redecide_anchor() {
    let test_data = TestData::new(4).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    // Treat view index 1 as the persisted decided anchor; index 2 is the first
    // view decided after the restart and its `justify_qc` certifies the anchor.
    let anchor = &test_data.views[1];
    let decider = &test_data.views[2];
    let anchor_view = anchor.view_number;
    assert_ne!(
        anchor_view,
        ViewNumber::genesis(),
        "anchor must be a non-genesis view to exercise the chain-walk bound"
    );

    let mut harness =
        ConsensusHarness::restarted_from(0, anchor.proposal.data.clone(), anchor.cert1.clone(), [])
            .await;
    assert_eq!(
        harness.consensus.last_decided_view(),
        anchor_view,
        "restart must seed last_decided_view from the anchor, not genesis"
    );

    // Drive the first decide after the restart at the next view.
    harness
        .apply_pair(decider.proposal_input_consensus(&node_key))
        .await;
    harness.apply(decider.block_reconstructed_input()).await;
    harness.apply(decider.cert1_input()).await;
    harness.apply(decider.cert2_input()).await;

    let decided_views: Vec<ViewNumber> = harness
        .outputs()
        .iter()
        .filter_map(|o| match o {
            ConsensusOutput::LeafDecided { leaves, .. } => Some(leaves),
            _ => None,
        })
        .flatten()
        .map(|leaf| leaf.view_number())
        .collect();

    assert!(
        !decided_views.is_empty(),
        "the view after the anchor should decide"
    );
    assert!(
        decided_views.iter().all(|view| *view > anchor_view),
        "the decide re-included the anchor view {anchor_view:?}; decided {decided_views:?}"
    );
}

/// A restart holds its anchor under the commitment that certifies the anchor,
/// even when the high QC it restarts with is for a later view.
#[tokio::test]
async fn test_restart_holds_anchor_under_its_own_commitment() {
    let test_data = TestData::new(4).await;
    let anchor = &test_data.views[1];
    let later = &test_data.views[2];
    let anchor_commit = proposal_commitment(&anchor.proposal.data);
    assert_ne!(
        later.cert1.data.leaf_commit, anchor_commit,
        "setup: the high QC names another proposal than the anchor"
    );

    let harness = ConsensusHarness::restarted_from(
        0,
        anchor.proposal.data.clone(),
        later.cert1.clone(),
        [later.proposal.data.clone()],
    )
    .await;

    assert_eq!(
        harness
            .consensus
            .proposals()
            .get(anchor.view_number, anchor_commit)
            .map(proposal_commitment),
        Some(anchor_commit),
        "the anchor is found by the commitment its certificate names"
    );
}

/// Certificates re-delivered after a restart for views this node already
/// acted in must not re-record the view's Vote action or re-cast its phase-2
/// vote once the Cert2 is known; a late Cert2 must still *decide* the view.
#[tokio::test]
async fn test_no_revote2_for_restart_barred_views() {
    let test_data = TestData::new(4).await;
    // Decided up to view 2 (the anchor) and voted in view 3 before going down.
    let anchor = &test_data.views[1];
    let voted = &test_data.views[2];
    let anchor_view = anchor.view_number;

    let mut harness = ConsensusHarness::restarted_from(
        0,
        anchor.proposal.data.clone(),
        anchor.cert1.clone(),
        [voted.proposal.data.clone()],
    )
    .await;
    // Raise the action bar to the voted view, as `Coordinator::maker` does.
    harness.resume_from_restart(anchor_view, anchor_view + 1, voted.view_number);

    // A peer relays the missed Cert2s before re-broadcasting the Cert1s.
    harness.apply(anchor.cert2_input()).await;
    harness.apply(anchor.cert1_input()).await;
    harness.apply(voted.cert2_input()).await;
    harness.apply(voted.cert1_input()).await;

    assert!(
        any(harness.outputs(), |o| decides_view(o, *voted.view_number)),
        "a late cert2 must still decide the undecided barred view"
    );
    assert!(
        !any(harness.outputs(), is_vote2),
        "must not re-cast a phase-2 vote in a view acted in before the restart"
    );
    assert_eq!(
        count_matching(harness.outputs(), is_record_action),
        0,
        "no action may be re-recorded for views acted in before the restart"
    );
}

/// If Cert1 formed before a crash but no Cert2 did, the restarted node must
/// re-cast its (identical) phase-2 vote — without the barred quorum's re-votes
/// the Cert2 can never form — while not re-recording the Vote action.
#[tokio::test]
async fn test_revote2_after_restart_without_cert2() {
    // Tests behaviour before 0.7.
    crate::helpers::pin_test_version(versions::NEW_PROTOCOL_VERSION);
    let test_data = TestData::new(4).await;
    let anchor = &test_data.views[1];
    let voted = &test_data.views[2];
    let anchor_view = anchor.view_number;

    let mut harness = ConsensusHarness::restarted_from(
        0,
        anchor.proposal.data.clone(),
        anchor.cert1.clone(),
        [voted.proposal.data.clone()],
    )
    .await;
    harness.resume_from_restart(anchor_view, anchor_view + 1, voted.view_number);

    // A peer re-broadcasts Cert1 for the voted view; no Cert2 exists anywhere.
    harness.apply(voted.cert1_input()).await;

    assert_eq!(
        count_matching(harness.outputs(), is_vote2),
        1,
        "the phase-2 vote must be re-cast after restart when no cert2 exists"
    );
    assert_eq!(
        count_matching(harness.outputs(), is_record_action),
        0,
        "re-casting the vote must not re-record the view's Vote action"
    );
}

/// A replayed Cert1+Cert2 pair for a view below the restart anchor (decided
/// in the previous run) must not re-decide it: the floor is pinned there.
#[tokio::test]
async fn test_no_redecide_below_restart_anchor() {
    let test_data = TestData::new(4).await;
    let decided = &test_data.views[1];
    let anchor = &test_data.views[2];
    let anchor_view = anchor.view_number;

    let mut harness =
        ConsensusHarness::restarted_from(0, anchor.proposal.data.clone(), anchor.cert1.clone(), [])
            .await;
    // Make the pre-anchor proposal available so only the floor stands between
    // the replayed certificates and a duplicate decide.
    harness.seed_proposals([decided.proposal.data.clone()]);
    harness.resume_from_restart(anchor_view, anchor_view + 1, anchor_view);

    harness.apply(decided.cert1_input()).await;
    harness.apply(decided.cert2_input()).await;

    assert!(
        !any(harness.outputs(), is_leaf_decided),
        "a replayed certificate pair below the restart anchor must not re-decide"
    );
}

/// A restarted node is in the view after its high QC, the view its timer runs for.
///
/// Its timeout for that view is answered with a timeout vote. After all nodes restart, these
/// votes are the only way past a leader that does not propose. The high QC is for a later
/// view than the anchor: a timeout for the view after the anchor is answered wherever the
/// node is.
#[tokio::test]
async fn restarted_node_times_out_the_view_after_its_high_qc() {
    let test_data = TestData::new(4).await;
    let anchor = &test_data.views[1];
    let high_qc = &test_data.views[2];
    let anchor_view = anchor.view_number;
    let resume_view = high_qc.view_number + 1;

    let mut harness = ConsensusHarness::restarted_from(
        0,
        anchor.proposal.data.clone(),
        high_qc.cert1.clone(),
        [high_qc.proposal.data.clone()],
    )
    .await;
    harness.resume_from_restart(anchor_view, anchor_view + 1, high_qc.view_number);
    assert_eq!(harness.consensus.current_view(), resume_view);

    harness.apply(ConsensusInput::Timeout(resume_view)).await;
    assert_eq!(count_matching(harness.outputs(), is_send_timeout_vote), 1);
}

/// A timeout for a view below `current_view` is ignored entirely: no
/// timeout vote is signed or broadcast. Regression test for restarted
/// nodes being dragged back to long-past views (e.g. the protocol-upgrade
/// cutover) by joining stale timeouts via `TimeoutOneHonest`.
#[tokio::test]
async fn test_stale_timeout_ignored() {
    let mut harness = ConsensusHarness::new(0).await;

    harness.set_view(ViewNumber::new(5), EpochNumber::genesis());

    // Timeout for view 2 (< current view 5) must not produce a vote.
    harness
        .apply(ConsensusInput::Timeout(ViewNumber::new(2)))
        .await;
    assert!(
        !any(harness.outputs(), is_send_timeout_vote),
        "must not sign a timeout vote for a view below the current view"
    );

    // Timeout at the current view still produces a vote.
    harness
        .apply(ConsensusInput::Timeout(ViewNumber::new(5)))
        .await;
    assert!(
        any(harness.outputs(), is_send_timeout_vote),
        "timeout at the current view must still produce a vote"
    );
}

/// A timeout certificate advancing into a view below `current_view` moves
/// the node to no view: no `ViewChanged` is emitted and the certificate is not
/// rebroadcast. Regression test: stale TCs (e.g. formed around the
/// protocol-upgrade cutover by restarted nodes) must not drag a caught-up
/// node's view backwards.
#[tokio::test]
async fn test_stale_timeout_certificate_moves_no_view() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(6).await;

    harness.set_view(ViewNumber::new(5), EpochNumber::genesis());

    // TC certifying view 2 advances into view 3 (< current view 5).
    harness.apply(test_data.views[1].timeout_cert_input()).await;

    assert!(
        !any(harness.outputs(), is_view_changed),
        "stale timeout certificate must not change the view"
    );
    assert!(
        !any(harness.outputs(), is_send_timeout_cert),
        "stale timeout certificate must not be rebroadcast"
    );

    // A TC certifying the current view (advancing into view 6) still works.
    harness.apply(test_data.views[4].timeout_cert_input()).await;
    assert!(
        any(harness.outputs(), is_view_changed),
        "timeout certificate over the current view must still advance the view"
    );
    assert!(
        any(harness.outputs(), is_send_timeout_cert),
        "timeout certificate over the current view must still be forwarded"
    );
}

/// Vote1 is held until the Vote action and the proposal are durably stored,
/// and the action record is requested exactly once.
#[tokio::test]
async fn test_vote1_gated_on_storage() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(2).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let view = ViewNumber::new(1);
    let commit = proposal_commitment(&test_data.views[0].proposal.data);
    let consensus = &mut harness.consensus;
    let mut outbox = Outbox::new();

    let (proposal_input, vid_share_input) = test_data.views[0].proposal_input_consensus(&node_key);
    consensus.apply(proposal_input, &mut outbox);
    consensus.apply(vid_share_input, &mut outbox);
    consensus.apply(
        state_verified_input(&test_data.views[0].proposal.data, view),
        &mut outbox,
    );

    assert!(!any(&outbox, is_vote1), "vote1 must wait for storage");
    assert_eq!(count_matching(&outbox, is_record_action), 1);

    consensus.apply(
        ConsensusInput::Stored(StorageOutput::Action(view, ActionKind::Vote)),
        &mut outbox,
    );
    assert!(!any(&outbox, is_vote1), "vote1 must wait for the proposal");

    consensus.apply(
        ConsensusInput::Stored(StorageOutput::Proposal(view, commit)),
        &mut outbox,
    );
    assert_eq!(count_matching(&outbox, is_vote1), 1);

    consensus.apply(
        ConsensusInput::Stored(StorageOutput::Proposal(view, commit)),
        &mut outbox,
    );
    assert_eq!(
        count_matching(&outbox, is_vote1),
        1,
        "re-delivered confirmations must not double-send"
    );
}

/// The lock update and view change fire as soon as cert1 is valid, but
/// vote2 is held until the node's own VID share is durably stored.  Vote1
/// and vote2 for the same view share a single action record.
#[tokio::test]
async fn test_vote2_gated_on_vid_storage() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let view = ViewNumber::new(1);
    let commit = proposal_commitment(&test_data.views[0].proposal.data);
    let consensus = &mut harness.consensus;
    let mut outbox = Outbox::new();

    let (proposal_input, vid_share_input) = test_data.views[0].proposal_input_consensus(&node_key);
    consensus.apply(proposal_input, &mut outbox);
    consensus.apply(vid_share_input, &mut outbox);
    consensus.apply(
        state_verified_input(&test_data.views[0].proposal.data, view),
        &mut outbox,
    );
    consensus.apply(
        ConsensusInput::Stored(StorageOutput::Action(view, ActionKind::Vote)),
        &mut outbox,
    );
    consensus.apply(
        ConsensusInput::Stored(StorageOutput::Proposal(view, commit)),
        &mut outbox,
    );
    assert_eq!(count_matching(&outbox, is_vote1), 1);

    consensus.apply(test_data.views[0].block_reconstructed_input(), &mut outbox);
    consensus.apply(test_data.views[0].cert1_input(), &mut outbox);

    assert!(any(&outbox, is_view_changed), "lock update is not gated");
    assert!(!any(&outbox, is_vote2), "vote2 must wait for the VID share");

    consensus.apply(
        ConsensusInput::Stored(StorageOutput::Vid(view)),
        &mut outbox,
    );
    assert!(
        !any(&outbox, is_vote2),
        "vote2 must wait for the locked QC to be persisted"
    );

    consensus.apply(
        ConsensusInput::Stored(StorageOutput::HighQc(LockView::of(
            &test_data.views[0].cert1,
        ))),
        &mut outbox,
    );
    assert_eq!(count_matching(&outbox, is_vote2), 1);
    assert_eq!(
        count_matching(&outbox, is_record_action),
        1,
        "vote1 and vote2 share one action record per view"
    );
}

/// A pending vote1 is dropped if its view times out before the storage
/// confirmations arrive.
#[tokio::test]
async fn test_pending_vote1_dropped_on_timeout() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(2).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let view = ViewNumber::new(1);
    let commit = proposal_commitment(&test_data.views[0].proposal.data);
    let consensus = &mut harness.consensus;
    let mut outbox = Outbox::new();

    let (proposal_input, vid_share_input) = test_data.views[0].proposal_input_consensus(&node_key);
    consensus.apply(proposal_input, &mut outbox);
    consensus.apply(vid_share_input, &mut outbox);
    consensus.apply(
        state_verified_input(&test_data.views[0].proposal.data, view),
        &mut outbox,
    );
    assert_eq!(count_matching(&outbox, is_record_action), 1);

    consensus.apply(ConsensusInput::Timeout(view), &mut outbox);
    consensus.apply(
        ConsensusInput::Stored(StorageOutput::Action(view, ActionKind::Vote)),
        &mut outbox,
    );
    consensus.apply(
        ConsensusInput::Stored(StorageOutput::Proposal(view, commit)),
        &mut outbox,
    );
    assert!(
        !any(&outbox, is_vote1),
        "vote1 for a timed-out view must not be released"
    );
}

/// SendProposal is released only after the proposal is persisted and the
/// Propose action is recorded.
#[tokio::test]
async fn test_proposal_release_follows_storage() {
    let test_data = TestData::new(4).await;
    let leader_for_view_2 = test_data.views[1].leader_public_key;
    let leader_index = node_index_for_key(&leader_for_view_2);
    let mut harness = ConsensusHarness::new(leader_index).await;

    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&leader_for_view_2))
        .await;
    harness.apply(test_data.views[0].cert1_input()).await;

    let outputs: Vec<_> = harness.outputs().iter().cloned().collect();
    let send = outputs.iter().position(is_proposal).expect("proposal sent");
    let persist = outputs
        .iter()
        .position(is_persist_proposal)
        .expect("proposal persisted");
    let action = outputs
        .iter()
        .position(|o| matches!(o, ConsensusOutput::RecordAction(_, ActionKind::Propose)))
        .expect("propose action recorded");
    assert!(persist < send, "proposal must be persisted before sending");
    assert!(
        action < send,
        "propose action must be recorded before sending"
    );
}

/// Seeded proposals land in `self.proposals` and surface as undecided leaves.
#[tokio::test]
async fn test_seed_proposals_populates_undecided_chain() {
    let test_data = TestData::new(4).await;
    let mut harness = ConsensusHarness::new(0).await;

    harness.seed_proposals(test_data.views.iter().map(|v| v.proposal.data.clone()));

    for view in &test_data.views {
        let seeded = harness
            .consensus
            .proposal_at(view.view_number)
            .expect("seeded proposal available");
        assert_eq!(
            proposal_commitment(seeded),
            proposal_commitment(&view.proposal.data),
            "seeded proposal at view {} differs from the persisted proposal",
            view.view_number
        );
    }

    let undecided: Vec<_> = harness
        .consensus
        .undecided_leaves()
        .map(|leaf| leaf.view_number())
        .collect();
    assert_eq!(
        undecided,
        test_data
            .views
            .iter()
            .map(|v| v.view_number)
            .collect::<Vec<_>>(),
        "every seeded proposal should surface as an undecided leaf"
    );
}

/// `template`'s proposal re-parented onto `parent` and re-signed by `template`'s
/// leader, with `evidence` as the view-change certificate for the gap.
///
/// The payload is `template`'s, so the VID shares dispersed for that view still
/// match it and only the ancestry differs. That is what makes a competing branch
/// out of material the honest nodes already hold.
fn reparented_proposal(
    template: &TestView,
    parent: &TestView,
    evidence: TimeoutEvidence<TestTypes>,
) -> SignedProposal<TestTypes, Proposal<TestTypes>> {
    let parent_leaf: Leaf2<TestTypes> = parent.proposal.data.clone().into();
    let mut proposal = template.proposal.data.clone();
    proposal.block_header = TestBlockHeader::new(
        &parent_leaf,
        template.proposal.data.block_header.payload_commitment,
        template
            .proposal
            .data
            .block_header
            .builder_commitment
            .clone(),
        template.proposal.data.block_header.metadata,
        TEST_VERSIONS.test.base,
    );
    proposal.justify_qc = parent.cert1.clone();
    proposal.view_change_evidence = Some(evidence);

    let signature = <BLSPubKey as SignatureKey>::sign(
        &template.leader_private_key,
        proposal_commitment(&proposal).as_ref(),
        SchemeId::Bls,
    )
    .expect("sign re-parented proposal");
    SignedProposal::new(proposal, signature)
}

/// Under the certificate rule a `Cert1` alone moves the node to the view after
/// it, without the block or its payload; it locks on it only once it holds both.
#[tokio::test]
async fn test_cert1_alone_is_grounds_for_the_next_view() {
    let test_data = TestData::new(1).await;
    let view = &test_data.views[0];

    let mut harness =
        ConsensusHarness::new_with_upgrade_lock(0, 10, test_timeout_epoch_lock()).await;
    harness.apply(view.cert1_input()).await;
    assert_eq!(harness.consensus.current_view(), view.view_number + 1);
    assert!(
        harness.consensus.lock_view().is_none(),
        "no lock without the block and its payload"
    );
}

/// A `Cert1` that advances nothing is still recorded, and locked on.
///
/// The node is past view 1 because view 3's certificate moved it there, but it
/// is not locked on view 1: that certificate never reached it. When it arrives
/// as catch-up evidence, it names a view behind the node, and it is still the
/// only copy the node will get.
#[tokio::test]
async fn test_advance_view_records_a_certificate_behind_the_view() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let advance = |i: usize| {
        ConsensusInput::AdvanceView(crate::cert_verifier::ValidCert::new(
            test_data.views[i].cert1.clone(),
            test_data.views[i].epoch_number,
        ))
    };

    // View 1's block arrives, but not its certificate.
    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[0].block_reconstructed_input())
        .await;
    harness.apply(advance(2)).await;
    assert_eq!(
        harness.consensus.current_view(),
        ViewNumber::new(4),
        "setup: view 3's certificate moves the node past view 1"
    );
    assert_ne!(
        harness.consensus.lock_view().map(|lock| lock.view),
        Some(ViewNumber::new(1)),
        "setup: the node is not locked on view 1"
    );

    harness.apply(advance(0)).await;
    assert!(
        harness.consensus.cert1_at(ViewNumber::new(1)).is_some(),
        "the certificate for view 1 is recorded"
    );
    assert_eq!(
        harness.consensus.lock_view().map(|lock| lock.view),
        Some(ViewNumber::new(1)),
        "and the node locks on it, holding the block"
    );
    assert_eq!(
        harness.consensus.current_view(),
        ViewNumber::new(4),
        "without moving the view back"
    );
}

/// One node does not vote for both sides of a fork.
///
/// A single-node version of `tests::safety`, which builds the same conflict out
/// of a whole committee. The two commits of a fork need two quorums, and two
/// quorums drawn from `3f + 1` nodes meet in an honest node, so a fork needs one
/// node to vote on both sides. This drives exactly that node.
///
/// The setup is what makes the second vote reachable at all. The lock is the
/// only thing that rejects a proposal reaching back past view 3, and it advances
/// only on a phase-2 vote, which needs the block. So a node holding view 3's
/// *certificate* but not its *block* is past view 3 and still unlocked: it
/// accepts a proposal parented at view 1 and votes phase-1 for it. When view 3's
/// block finally lands, everything a phase-2 vote there requires is present.
///
/// `Consensus::voted_for_branch_excluding` is what refuses it — the phase-1 vote
/// at view 6 was justified at view 1, so the branch it endorsed holds no block
/// for view 3.
#[tokio::test]
async fn test_no_fork_votes_from_one_node() {
    // Tests behaviour before 0.7.
    crate::helpers::pin_test_version(versions::NEW_PROTOCOL_VERSION);
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(6).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    // View 1 arrives in full, so the node locks there. The fork's proposal is
    // parented here, which is what lets it pass the admission check.
    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[0].block_reconstructed_input())
        .await;
    harness.apply(test_data.views[0].cert1_input()).await;
    assert_eq!(
        harness.consensus.lock_view().map(|lock| lock.view),
        Some(ViewNumber::new(1)),
        "view 1 arrived in full, so it should be locked"
    );

    // The certificate for view 3 arrives but its block does not: the node
    // leaves view 3 behind without locking on it.
    harness
        .apply(ConsensusInput::AdvanceView(
            crate::cert_verifier::ValidCert::new(
                test_data.views[2].cert1.clone(),
                test_data.views[2].epoch_number,
            ),
        ))
        .await;
    assert_eq!(
        (
            harness.consensus.current_view(),
            harness.consensus.lock_view().map(|lock| lock.view)
        ),
        (ViewNumber::new(4), Some(ViewNumber::new(1))),
        "past view 3, still locked at view 1"
    );

    // The competing proposal: view 6, parented at view 1, so it skips view 3
    // entirely. The timeout certificate for view 5 is what lets it reach back.
    let signed = reparented_proposal(
        &test_data.views[5],
        &test_data.views[0],
        test_data.views[4].timeout_cert.clone(),
    );

    harness
        .apply(ConsensusInput::Proposal(
            test_data.views[5].leader_public_key,
            crate::message::ProposalMessage::validated(signed),
        ))
        .await;
    harness
        .apply(ConsensusInput::VidShare(
            test_data.views[5].vid_share_for(&node_key),
        ))
        .await;

    // The phase-1 vote is parked pending persistence, so the recorded action is
    // the decision to vote; counting sends alone understates it. At view 6 that
    // action can only be the phase-1 vote, since no `Certificate1` for view 6 is
    // ever supplied.
    let voted_fork = harness.outputs().iter().any(|o| {
        matches!(o, ConsensusOutput::RecordAction(v, ActionKind::Vote)
            if *v == ViewNumber::new(6))
    });
    assert!(
        voted_fork,
        "the forked proposal should have been admitted and voted on"
    );

    // The block for view 3 lands at last. Phase-2 votes are sent directly, so
    // `SendVote2` at view 3 is unambiguous — unlike the recorded action, which
    // view 3's phase-1 vote also produces.
    harness
        .apply_pair(test_data.views[2].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[2].block_reconstructed_input())
        .await;
    harness.apply(test_data.views[2].cert1_input()).await;

    let view3_commit = proposal_commitment(&test_data.views[2].proposal.data);
    let voted_committed = harness.outputs().iter().any(|o| {
        matches!(o, ConsensusOutput::SendVote2(v)
            if v.data.leaf_commit == view3_commit)
    });

    assert!(
        !voted_committed,
        "one node voted for both sides of a fork: phase-1 at view 6 on a branch parented at view \
         1, and phase-2 at view 3"
    );
}

/// The same fork with the two votes in the opposite order.
///
/// [`test_no_fork_votes_from_one_node`] has the phase-1 vote on the competing
/// branch come first, and `Consensus::voted_for_branch_excluding` refuses the
/// phase-2 vote that would follow. Swapping the order gives the node the same
/// pair of votes by a different route, and nothing about a fork says which
/// arrives first.
///
/// What separates the two orders is when a proposal is measured against the
/// lock. `handle_proposal_with_vid_share` checks it on arrival, once, and the
/// phase-1 vote can be cast much later: it waits on state validation, which a
/// real node runs asynchronously. A phase-2 vote in that window takes the lock,
/// and the check that would have caught the competing proposal has already
/// passed. `maybe_vote_1` re-checks for that reason.
///
/// The harness answers `RequestState` inline, so the window has to be opened
/// deliberately with [`ConsensusHarness::defer_state`].
#[tokio::test]
async fn test_no_fork_votes_from_one_node_reversed() {
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(6).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    // View 1 in full, as before: the lock the competing proposal is parented on.
    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[0].block_reconstructed_input())
        .await;
    harness.apply(test_data.views[0].cert1_input()).await;
    assert_eq!(
        harness.consensus.lock_view().map(|lock| lock.view),
        Some(ViewNumber::new(1)),
        "view 1 arrived in full, so it should be locked"
    );

    // The competing proposal arrives while the node is still locked at view 1,
    // so it is admitted. Its state validation is withheld, which is the only
    // thing keeping the phase-1 vote from being cast right here.
    let signed = reparented_proposal(
        &test_data.views[5],
        &test_data.views[0],
        test_data.views[4].timeout_cert.clone(),
    );
    let fork_commit = proposal_commitment(&signed.data);

    harness.defer_state(ViewNumber::new(6));
    harness
        .apply(ConsensusInput::Proposal(
            test_data.views[5].leader_public_key,
            crate::message::ProposalMessage::validated(signed),
        ))
        .await;
    harness
        .apply(ConsensusInput::VidShare(
            test_data.views[5].vid_share_for(&node_key),
        ))
        .await;
    let acted_at_6 = |harness: &ConsensusHarness| {
        harness.outputs().iter().any(|o| {
            matches!(o, ConsensusOutput::RecordAction(v, ActionKind::Vote)
                if *v == ViewNumber::new(6))
        })
    };
    assert!(
        !acted_at_6(&harness),
        "the phase-1 vote should still be waiting on state validation"
    );

    // View 3 arrives in full and the node commits to it, taking the lock.
    harness
        .apply_pair(test_data.views[2].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply(test_data.views[2].block_reconstructed_input())
        .await;
    harness.apply(test_data.views[2].cert1_input()).await;

    let view3_commit = proposal_commitment(&test_data.views[2].proposal.data);
    let voted_committed = harness.outputs().iter().any(|o| {
        matches!(o, ConsensusOutput::SendVote2(v)
            if v.data.leaf_commit == view3_commit)
    });
    assert!(
        voted_committed,
        "view 3 arrived in full, so the node should have voted phase-2 there"
    );
    assert_eq!(
        harness.consensus.lock_view().map(|lock| lock.view),
        Some(ViewNumber::new(3)),
        "the phase-2 vote should have taken the lock at view 3"
    );

    // Only now does view 6's state validation come back. The proposal skips
    // view 3, which the node has since committed to.
    harness.release_state(ViewNumber::new(6)).await;

    let sent_fork_vote1 = harness.outputs().iter().any(|o| {
        matches!(o, ConsensusOutput::SendVote1(v)
            if v.vote.data.leaf_commit == fork_commit)
    });
    assert!(
        !(acted_at_6(&harness) || sent_fork_vote1),
        "one node voted for both sides of a fork: phase-2 at view 3, and phase-1 at view 6 on a \
         branch parented at view 1"
    );
}

/// A VID share pairs with a proposal only when the two name the same epoch.
///
/// The share's epoch is supplied by its disperser and covered by no signature,
/// so a share naming another epoch must not become the one this node votes on,
/// stores or broadcasts — and, just as importantly, must not consume the
/// view: the honest share has to remain free to arrive and pair.
#[tokio::test]
async fn vid_share_pairs_only_within_the_proposals_epoch() {
    let test_data = TestData::new(1).await;
    let view = &test_data.views[0];
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let mut harness = ConsensusHarness::new(0).await;

    let is_paired = |output: &ConsensusOutput<TestTypes>| {
        matches!(output, ConsensusOutput::ProposalPaired { .. })
    };

    let (proposal, honest_share) = view.proposal_input_consensus(&node_key);
    let mut relabelled = view.vid_share_for(&node_key);
    relabelled.epoch = relabelled.epoch.map(|epoch| epoch + 1);
    relabelled.target_epoch = relabelled.epoch;

    harness.apply(proposal).await;
    harness.apply(ConsensusInput::VidShare(relabelled)).await;
    assert!(
        !any(harness.outputs(), is_paired),
        "a share naming another epoch must not pair with the proposal"
    );
    assert!(
        !any(harness.outputs(), is_vote1),
        "and must not produce a vote"
    );

    // The proposal is still waiting, so its own share pairs when it arrives.
    harness.apply(honest_share).await;
    assert!(
        any(harness.outputs(), is_paired),
        "the honest share must still pair after the relabelled one was refused"
    );
    assert!(any(harness.outputs(), is_vote1), "and must produce a vote");
}

/// A block's epoch follows its own height, so one built on the last parent of
/// an epoch belongs to the next — timeout or not. The request epoch decides
/// which committee the block is dispersed to and which total weight its
/// payload commitment is built under, so it has to be the epoch the proposal
/// will name, not the certificate's.
#[tokio::test]
async fn timeout_at_an_epoch_boundary_requests_the_next_epoch() {
    const EPOCH_HEIGHT: u64 = 10;

    // `parent_idx` is the view whose block the proposal chains from; the
    // request is for the view after it.
    async fn request_epoch_after_timeout(parent_idx: usize, epoch: EpochNumber) -> EpochNumber {
        let test_data = TestData::new_with_epoch_height(parent_idx + 2, EPOCH_HEIGHT).await;
        let parent = &test_data.views[parent_idx];
        let next_view = ViewNumber::new(parent_idx as u64 + 2);

        // The node that leads the next view in the epoch its block falls in.
        let probe = ConsensusHarness::new_with_epoch_height(0, EPOCH_HEIGHT).await;
        let leader = probe
            .consensus
            .leader_of(next_view, epoch)
            .expect("a leader for the next view");
        let mut harness =
            ConsensusHarness::new_with_epoch_height(node_index_for_key(&leader), EPOCH_HEIGHT)
                .await;

        harness
            .apply_pair(parent.proposal_input_consensus(&leader))
            .await;
        harness.apply(parent.block_reconstructed_input()).await;
        harness.apply(parent.cert1_input()).await;
        harness.apply(parent.timeout_cert_input()).await;

        // Scope to the view under test: the setup steps and `maybe_propose`'s
        // re-request path emit their own requests, and taking the first would
        // assert on one of those instead.
        let epochs: Vec<EpochNumber> = harness
            .outputs()
            .iter()
            .filter_map(|output| match output {
                ConsensusOutput::RequestBlockAndHeader(request) if request.view == next_view => {
                    Some(request.epoch)
                },
                _ => None,
            })
            .collect();
        assert!(
            !epochs.is_empty(),
            "the leader requests a block for view {next_view} after the timeout"
        );
        assert!(
            epochs.iter().all(|e| *e == epochs[0]),
            "every request for view {next_view} must name one epoch, got {epochs:?}"
        );
        epochs[0]
    }

    // View 10 carries block 10, the last of epoch 1, so the block built on it
    // is the first of epoch 2.
    assert_eq!(
        request_epoch_after_timeout(9, EpochNumber::new(2)).await,
        EpochNumber::new(2),
        "a boundary parent must roll the request epoch over",
    );

    // A mid-epoch parent must not: the rollover is not unconditional.
    assert_eq!(
        request_epoch_after_timeout(4, EpochNumber::new(1)).await,
        EpochNumber::new(1),
        "a mid-epoch parent must keep the parent's epoch",
    );
}

/// Build the two consensus inputs for `view`, but with `state_cert` swapped in and the
/// leader's original signature left untouched.
fn tampered_proposal_inputs(
    view: &TestView,
    state_cert: LightClientStateUpdateCertificateV2<TestTypes>,
    recipient_key: &BLSPubKey,
) -> (ConsensusInput<TestTypes>, ConsensusInput<TestTypes>) {
    let mut data = view.proposal.data.clone();
    data.state_cert = Some(state_cert);
    let message = ProposalMessage::validated(SignedProposal {
        data,
        signature: view.proposal.signature.clone(),
        _pd: PhantomData,
    });
    (
        ConsensusInput::Proposal(view.leader_public_key, message),
        ConsensusInput::VidShare(view.vid_share_for(recipient_key)),
    )
}

/// A state_cert the validator never checked must not reach `state_certs`.
///
/// `Leaf2::from_quorum_proposal` discards `state_cert` and the leader signs
/// `leaf.commit()`, so the field contributes nothing to the signed commitment: the
/// `commit_before == commit_after` assertion is the proof, and anyone relaying a proposal
/// can substitute the field. `Validator::state_cert` early-returns `Ok(())` when the
/// parent QC is not at an epoch root, so a certificate attached to an ordinary proposal is
/// never correspondence-checked or signature-checked. `Consensus` must therefore refuse to
/// store it, or it would sit in an epoch slot of the attacker's choosing.
#[tokio::test]
async fn test_unvalidated_state_cert_is_not_stored() {
    const EPOCH_HEIGHT: u64 = 10;

    let mut harness = ConsensusHarness::new_with_epoch_height(0, EPOCH_HEIGHT).await;
    let test_data = TestData::new_with_epoch_height(2, EPOCH_HEIGHT).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let view = &test_data.views[0];

    // Precondition: a non-epoch-root parent QC is what makes the validator skip entirely.
    let parent_block = view.proposal.data.justify_qc.data.block_number;
    assert!(
        parent_block.is_none_or(|bn| !epoch_length(EPOCH_HEIGHT).position(bn).is_root()),
        "fixture precondition: parent QC must not be an epoch root, got {parent_block:?}"
    );
    assert!(
        view.proposal.data.state_cert.is_none(),
        "fixture precondition: an ordinary proposal carries no state_cert"
    );

    // Use the QC's real epoch and view, so only `is_epoch_root` can reject this forgery.
    let qc_epoch = view
        .proposal
        .data
        .justify_qc
        .data
        .epoch()
        .expect("fixture precondition: justify_qc must carry an epoch");
    let qc_view = view.proposal.data.justify_qc.view_number();

    let forged = build_state_cert_for_test(
        &view.proposal.data.block_header,
        qc_view,
        qc_epoch,
        &view.stake_table_state,
        1,
    );

    let commit_before = proposal_commitment(&view.proposal.data);
    let mut with_cert = view.proposal.data.clone();
    with_cert.state_cert = Some(forged.clone());
    let commit_after = proposal_commitment(&with_cert);
    assert_eq!(
        commit_before, commit_after,
        "attaching state_cert changed the signed commitment; if this ever fails the field became \
         bound to the signature and this class of tampering is closed"
    );

    assert!(
        harness.consensus.state_cert_for_epoch(qc_epoch).is_none(),
        "epoch slot must start empty"
    );

    harness
        .apply_pair(tampered_proposal_inputs(view, forged, &node_key))
        .await;

    assert!(
        harness.consensus.state_cert_for_epoch(qc_epoch).is_none(),
        "an unvalidated state_cert reached `state_certs` off a non-epoch-root parent, even though \
         its epoch and view matched the QC"
    );
}

/// The legitimate path still works: an epoch-root-parent proposal lands its state_cert.
///
/// The counterpart to `test_unvalidated_state_cert_is_not_stored`. Without this, gating
/// storage too aggressively would silently stop nodes proposing at epoch boundaries:
/// `maybe_propose` returns without proposing when `state_certs` has no entry for the
/// parent epoch.
#[tokio::test]
async fn test_validated_state_cert_is_stored() {
    const EPOCH_HEIGHT: u64 = 10;

    let mut harness = ConsensusHarness::new_with_epoch_height(0, EPOCH_HEIGHT).await;
    let test_data = TestData::new_with_epoch_height(8, EPOCH_HEIGHT).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;

    // The fixture attaches a state_cert to exactly the view whose justify_qc points at an
    // epoch-root block, which is the only shape the validator actually checks.
    let view = test_data
        .views
        .iter()
        .find(|v| v.proposal.data.state_cert.is_some())
        .expect(
            "fixture precondition: some view must carry a state_cert; if this fails the test data \
             no longer covers an epoch-root parent and this test proves nothing",
        );

    let parent_block = view
        .proposal
        .data
        .justify_qc
        .data
        .block_number
        .expect("a state_cert-bearing proposal must have a parent block number");
    assert!(
        epoch_length(EPOCH_HEIGHT).position(parent_block).is_root(),
        "fixture precondition: parent QC must be an epoch root, got block {parent_block}"
    );

    let epoch = view
        .proposal
        .data
        .state_cert
        .as_ref()
        .expect("checked above")
        .epoch;
    assert!(
        harness.consensus.state_cert_for_epoch(epoch).is_none(),
        "epoch slot must start empty"
    );

    harness
        .apply_pair(view.proposal_input_consensus(&node_key))
        .await;

    assert!(
        harness.consensus.state_cert_for_epoch(epoch).is_some(),
        "a validated state_cert on an epoch-root-parent proposal must be stored, or leaders \
         cannot propose across the epoch boundary"
    );
}

/// A forged state_cert at a genuine epoch-root parent takes the whole proposal down with
/// it, before `Consensus` ever sees it.
///
/// The sibling test covers a non-epoch-root parent, where `Validator::state_cert` skips
/// the field entirely. Here the parent is a real epoch root, so the validator actually
/// checks the threshold signature. The forgery copies the genuine cert's epoch and view,
/// so only the signer count is wrong, a pass here would mean that check itself is broken.
#[tokio::test]
async fn test_forged_state_cert_at_epoch_root_fails_validation() {
    const EPOCH_HEIGHT: u64 = 10;

    let harness = ConsensusHarness::new_with_epoch_height(0, EPOCH_HEIGHT).await;
    let test_data = TestData::new_with_epoch_height(8, EPOCH_HEIGHT).await;

    // Same fixture as `test_validated_state_cert_is_stored`: the one view with a genuine
    // epoch-root parent.
    let view = test_data
        .views
        .iter()
        .find(|v| v.proposal.data.state_cert.is_some())
        .expect(
            "fixture precondition: some view must carry a state_cert; if this fails the test data \
             no longer covers an epoch-root parent and this test proves nothing",
        );

    let genuine = view
        .proposal
        .data
        .state_cert
        .as_ref()
        .expect("checked above");
    let forged = build_state_cert_for_test(
        &view.proposal.data.block_header,
        ViewNumber::new(genuine.light_client_state.view_number),
        genuine.epoch,
        &view.stake_table_state,
        1,
    );

    let mut tampered = view.proposal.data.clone();
    tampered.state_cert = Some(forged);

    let mut validator = ProposalValidator::new(
        harness.membership_coordinator.clone(),
        epoch_length(EPOCH_HEIGHT),
        test_upgrade_lock(),
        None,
    );
    validator.validate(ProposalMessage::unchecked(SignedProposal {
        data: tampered,
        signature: view.proposal.signature.clone(),
        _pd: PhantomData,
    }));

    match validator
        .next()
        .await
        .expect("validation task must produce a result")
    {
        Err(ValidationError::InvalidStateCert(_)) => {},
        Err(other) => panic!("expected InvalidStateCert, got: {other}"),
        Ok(_) => panic!("a state_cert with too few signers passed validation"),
    }
}

/// A cert1 stored by consensus records `Cert1VMinus1Obtained` once, whether it arrives in a
/// proposal's `justify_qc` or as a relayed cert input.
#[tokio::test]
async fn test_cert1_obtained_recorded_once_per_view() {
    let mut harness = ConsensusHarness::new(0).await;
    let tracer = Arc::new(RecordingTracer::default());
    harness.consensus.set_tracer(Some(tracer.handle()));
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let certified = *test_data.views[0].view_number;
    let obtained =
        |tracer: &RecordingTracer| tracer.count(certified, LeaderEvent::Cert1VMinus1Obtained);

    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;
    assert_eq!(obtained(&tracer), 0);

    harness
        .apply_pair(test_data.views[1].proposal_input_consensus(&node_key))
        .await;
    assert_eq!(obtained(&tracer), 1, "cert1 from the justify_qc");

    harness.apply(test_data.views[0].cert1_input()).await;
    assert_eq!(obtained(&tracer), 1, "a duplicate is not recorded again");
}

/// A cert1 delivered as an input before any proposal for its view is recorded once; the
/// proposal that later carries it in its `justify_qc` does not record it again.
#[tokio::test]
async fn test_cert1_input_before_proposal_recorded_once() {
    let mut harness = ConsensusHarness::new(0).await;
    let tracer = Arc::new(RecordingTracer::default());
    harness.consensus.set_tracer(Some(tracer.handle()));
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let certified = *test_data.views[0].view_number;
    let obtained = || tracer.count(certified, LeaderEvent::Cert1VMinus1Obtained);

    harness.apply(test_data.views[0].cert1_input()).await;
    assert_eq!(obtained(), 1, "cert1 input without a proposal");

    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;
    harness
        .apply_pair(test_data.views[1].proposal_input_consensus(&node_key))
        .await;
    assert_eq!(obtained(), 1, "the justify_qc does not record it again");
}

/// A cert2 stored by consensus records `Cert2VMinus1Obtained` once per view.
#[tokio::test]
async fn test_cert2_obtained_recorded_once_per_view() {
    let mut harness = ConsensusHarness::new(0).await;
    let tracer = Arc::new(RecordingTracer::default());
    harness.consensus.set_tracer(Some(tracer.handle()));
    let test_data = TestData::new(3).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let certified = *test_data.views[0].view_number;
    let obtained = || tracer.count(certified, LeaderEvent::Cert2VMinus1Obtained);

    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;
    assert_eq!(obtained(), 0);

    harness.apply(test_data.views[0].cert2_input()).await;
    assert_eq!(obtained(), 1);

    harness.apply(test_data.views[0].cert2_input()).await;
    assert_eq!(obtained(), 1, "a duplicate is not recorded again");
}

/// Every `RequestBlockAndHeader` output, including the re-request after a timeout certificate,
/// is stamped `RequestBlockHeaderQueued` for its view.
#[tokio::test]
async fn test_block_request_queued_stamped_for_every_request() {
    const EPOCH_HEIGHT: u64 = 10;
    let test_data = TestData::new_with_epoch_height(2, EPOCH_HEIGHT).await;
    let parent = &test_data.views[0];
    let next_view = ViewNumber::new(2);

    let probe = ConsensusHarness::new_with_epoch_height(0, EPOCH_HEIGHT).await;
    let leader = probe
        .consensus
        .leader_of(next_view, EpochNumber::new(1))
        .expect("a leader for the next view");
    let mut harness =
        ConsensusHarness::new_with_epoch_height(node_index_for_key(&leader), EPOCH_HEIGHT).await;
    let tracer = Arc::new(RecordingTracer::default());
    harness.consensus.set_tracer(Some(tracer.handle()));

    harness
        .apply_pair(parent.proposal_input_consensus(&leader))
        .await;
    harness.apply(parent.block_reconstructed_input()).await;
    harness.apply(parent.cert1_input()).await;
    harness.apply(parent.timeout_cert_input()).await;

    let requests = harness
        .outputs()
        .iter()
        .filter(|output| {
            matches!(output, ConsensusOutput::RequestBlockAndHeader(r) if r.view == next_view)
        })
        .count();
    assert!(requests > 0, "the leader requests a block for {next_view}");
    assert_eq!(
        tracer.count(*next_view, LeaderEvent::RequestBlockHeaderQueued),
        requests
    );
}

/// Two valid votes for an epoch root can certify it in different views. A
/// delayed first pair must not displace the state certificate of the later QC.
#[tokio::test]
async fn state_certs_of_the_same_epoch_are_kept_by_view() {
    let root = TestData::epoch_root().await;
    let epoch = root.epoch_number;
    let old_state = root.state_cert.clone().unwrap();
    let new_view = root.view_number + 1;
    let membership = mock_membership().membership_for_epoch(epoch).unwrap();
    let (_, key) = BLSPubKey::generated_from_seed_indexed([0; 32], 0);
    let newer = build_cert1(
        root.cert1.data.leaf_commit,
        epoch,
        5,
        &membership,
        new_view,
        &key,
    );
    let new_state = build_state_cert_for_test(
        &root.proposal.data.block_header,
        new_view,
        epoch,
        &old_state.next_stake_table_state,
        old_state.signatures.len() as u64,
    );
    let mut harness = ConsensusHarness::new(0).await;
    harness
        .apply(ConsensusInput::EpochRootCertificates {
            cert1: ValidCert::new(newer.clone(), epoch),
            state_cert: new_state.clone(),
        })
        .await;
    harness.apply(root.cert1_input()).await;

    assert_eq!(harness.consensus.state_cert_of(&newer), Some(&new_state));
    assert_eq!(
        harness.consensus.state_cert_of(&root.cert1),
        Some(&old_state)
    );
}
