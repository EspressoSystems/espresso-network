//! The one-honest indication for a view the node has already sent its own
//! timeout vote for.
//!
//! When `f + 1` timeout votes for a view arrive, at least one honest node gave
//! up on it, and the coordinator tells consensus so (`TimeoutOneHonest`). A
//! node that has not timed out the view yet joins with its own vote. A node
//! that already sent its timeout vote for the view has nothing to add: the
//! indication must not reach consensus, and no second vote for the view is
//! signed or sent.

use std::time::Duration;

use hotshot_example_types::node_types::TestTypes;
use hotshot_types::{
    data::ViewNumber, signature_key::BLSPubKey, traits::signature_key::SignatureKey,
    vote::HasViewNumber,
};
use versions::TIMEOUT_EPOCH_VERSION;

use super::common::{
    assertions::{
        any, is_block_reconstructed, is_cert1, is_state_validated, is_timeout, is_timeout_cert,
    },
    harness::TestHarness,
    utils::{TestData, TestView},
};
use crate::{
    consensus::{ConsensusInput, ConsensusOutput},
    helpers::{pin_test_version, test_timeout_epoch_lock},
    message::{Message, TimeoutVote, Validated},
    outbox::Outbox,
};

/// `SuccessThreshold` for 10 nodes of stake 1: (10*2)/3 + 1 = 7.
const THRESHOLD: u64 = 7;

/// `OneHonestThreshold` for 10 nodes of stake 1: 10/3 + 1 = 4.
const ONE_HONEST_THRESHOLD: u64 = 4;

/// The view the node times out, after it went through view 1.
const TIMED_OUT: u64 = 2;

/// How long the tests wait for an indication that must not reach consensus.
///
/// Each test follows the wait with a positive control: the same votes, topped
/// up to a quorum, form a timeout certificate. So the votes were tallied, and
/// the indication was due within the window.
const NO_INDICATION_WINDOW: Duration = Duration::from_millis(500);

/// After its own timer for a view sent its timeout vote, a node ignores the
/// `f + 1` timeout votes of its peers for that view: no `TimeoutOneHonest`
/// reaches consensus, and no second timeout vote goes out.
#[tokio::test]
async fn test_one_honest_after_own_timeout_vote_sends_no_second_vote() {
    let test_data = TestData::new(2).await;
    let mut harness = TestHarness::new(0).await;
    enter_view_2(&mut harness, &test_data).await;

    send_own_timeout_vote(&mut harness, ViewNumber::new(TIMED_OUT)).await;

    assert_one_honest_ignored(&mut harness, &test_data.views[1], |view, i| {
        view.timeout_vote_input(i, None)
    })
    .await;
}

/// The same for the timeout votes that sign the voter's lock: after its own
/// lock-carrying timeout vote for a view went out, `f + 1` lock-carrying peer
/// votes for that view bring no `TimeoutOneHonest` to consensus and no second
/// vote.
#[tokio::test]
async fn test_one_honest_after_own_lock_carrying_timeout_vote_sends_no_second_vote() {
    // `TestData` builds its proposals and votes at the test version, which must
    // be the version the harness runs at.
    pin_test_version(TIMEOUT_EPOCH_VERSION);
    let test_data = TestData::new(2).await;
    let mut harness = TestHarness::new_with_upgrade_lock(0, test_timeout_epoch_lock()).await;
    enter_view_2(&mut harness, &test_data).await;

    let own = send_own_timeout_vote(&mut harness, ViewNumber::new(TIMED_OUT)).await;
    let TimeoutVote::V3(ballot) = &own else {
        panic!("setup: the node's timeout vote must sign its lock, got {own:?}");
    };
    assert_eq!(
        ballot.lock().map(|qc| qc.view_number()),
        Some(test_data.views[0].view_number),
        "setup: the node's timeout vote carries its lock on view 1"
    );

    assert_one_honest_ignored(&mut harness, &test_data.views[1], |view, i| {
        view.timeout_vote3_input(i, None)
    })
    .await;
}

/// Take the node through view 1, so that it locks on view 1 and enters view 2.
async fn enter_view_2(harness: &mut TestHarness, test_data: &TestData) {
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let view_1 = &test_data.views[0];
    for fragment in view_1.vid_share_inputs(&node_key) {
        harness.message(fragment);
    }
    harness.message(view_1.proposal_input());
    for i in 0..THRESHOLD {
        harness.message(view_1.vote1_input(i));
        harness.message(view_1.vid_share_broadcast_input(i));
    }
    harness
        .process_until(|inputs| {
            assert!(!any(inputs, is_timeout));
            any(inputs, is_cert1)
                && any(inputs, is_block_reconstructed)
                && any(inputs, is_state_validated)
        })
        .await;
    assert_eq!(
        harness.current_view(),
        ViewNumber::new(TIMED_OUT),
        "setup: the node enters view {TIMED_OUT}"
    );
}

/// Fire the node's own timer for `view`, wait until its timeout vote goes out,
/// and return that vote.
async fn send_own_timeout_vote(
    harness: &mut TestHarness,
    view: ViewNumber,
) -> TimeoutVote<TestTypes> {
    harness.apply_and_process(ConsensusInput::Timeout(view));
    // A vote that signs the lock goes out once its timeout action is stored.
    harness
        .process_until_output(|outputs| !timeout_votes_for(outputs, view).is_empty())
        .await;
    let votes = timeout_votes_for(harness.outputs(), view);
    let [vote] = votes.as_slice() else {
        panic!("setup: expected one timeout vote for view {view}, got {votes:?}");
    };
    (*vote).clone()
}

/// Deliver `f + 1` peer timeout votes for `timed_out`, built by `peer_vote`,
/// and check that the node, which already sent its own vote for the view,
/// passes no `TimeoutOneHonest` to consensus and sends no second vote.
///
/// Then top the peer votes up to a quorum as the positive control: they form a
/// timeout certificate, so the votes were tallied.
async fn assert_one_honest_ignored(
    harness: &mut TestHarness,
    timed_out: &TestView,
    peer_vote: impl Fn(&TestView, u64) -> Message<TestTypes, Validated>,
) {
    let view = timed_out.view_number;

    // Peers only: node 0 is the harness's own node.
    for i in 1..=ONE_HONEST_THRESHOLD {
        harness.message(peer_vote(timed_out, i));
    }
    let inputs = harness.process_for(NO_INDICATION_WINDOW).await;
    assert!(
        !any(&inputs, |input| is_one_honest_for(input, view)),
        "the one-honest indication for view {view} reached consensus after the node had sent its \
         own timeout vote for it; inputs: {inputs:?}"
    );
    let votes = timeout_votes_for(harness.outputs(), view);
    assert_eq!(
        votes.len(),
        1,
        "the node must send one timeout vote for view {view}, got {votes:?}"
    );

    for i in ONE_HONEST_THRESHOLD + 1..=THRESHOLD {
        harness.message(peer_vote(timed_out, i));
    }
    harness
        .process_until(|inputs| {
            assert!(
                !any(inputs, |input| is_one_honest_for(input, view)),
                "the one-honest indication for view {view} reached consensus after the node had \
                 sent its own timeout vote for it; inputs: {inputs:?}"
            );
            any(inputs, is_timeout_cert)
        })
        .await;
    let votes = timeout_votes_for(harness.outputs(), view);
    assert_eq!(
        votes.len(),
        1,
        "the node must send one timeout vote for view {view}, got {votes:?}"
    );
}

fn is_one_honest_for(input: &ConsensusInput<TestTypes>, view: ViewNumber) -> bool {
    matches!(input, ConsensusInput::TimeoutOneHonest(v) if *v == view)
}

/// The timeout votes for `view` the node sent, in order.
fn timeout_votes_for(
    outputs: &Outbox<ConsensusOutput<TestTypes>>,
    view: ViewNumber,
) -> Vec<&TimeoutVote<TestTypes>> {
    outputs
        .iter()
        .filter_map(|output| match output {
            ConsensusOutput::SendTimeoutVote(vote, _) if vote.view_number() == view => Some(vote),
            _ => None,
        })
        .collect()
}
