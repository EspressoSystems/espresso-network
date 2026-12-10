//! A vote2 is owed down to the decide floor, also at a view this node has
//! decided past. What such a vote2 still waits on must then outlast the decide:
//! the storage writes that gate it, and the shares or the fetch its payload
//! comes from.

use std::{sync::atomic::Ordering, time::Duration};

use hotshot_example_types::node_types::TestTypes;
use hotshot_types::{
    data::ViewNumber,
    signature_key::BLSPubKey,
    traits::{block_contents::EncodeBytes, signature_key::SignatureKey},
};
use tokio::time::timeout;

use crate::{
    consensus::{ConsensusInput, ConsensusOutput},
    message::{
        Message, MessageType, Validated,
        fetch::Response,
        payload::{PayloadFetchMessage, PayloadResponseBody},
    },
    storage::{ActionKind, StorageOutput},
    tests::common::{
        assertions::{any, decides_view, is_vote2_for_view},
        harness::TestHarness,
        utils::{TestData, TestView},
    },
};

const NODE: u64 = 0;
const NUM_NODES: u64 = 10;

/// The view the vote2 is owed at.
const OWED_VIEW: u64 = 1;

/// The view decided before that vote2 can be sent: far enough past it that
/// nothing short of the decide floor still covers the owed view.
const DECIDED_VIEW: u64 = 7;

/// The writes a vote2 waits on are still running when a later view is
/// decided: they finish, and the vote2 is sent.
#[tokio::test]
async fn test_vote2_waiting_on_storage_is_sent_after_a_later_decide() {
    let test_data = test_data().await;
    let mut harness = TestHarness::new(NODE).await;
    let owed = &test_data.views[0];

    harness
        .storage()
        .should_return_err
        .store(true, Ordering::Relaxed);
    apply_proposal(&mut harness, owed);
    harness.apply_and_process(owed.block_reconstructed_input());
    harness.apply_and_process(owed.cert1_input());
    decide_past_owed_view(&mut harness, &test_data);

    harness
        .storage()
        .should_return_err
        .store(false, Ordering::Relaxed);
    expect_owed_vote2(&mut harness).await;
}

/// The shares of a payload this node lacks arrive after a later view is
/// decided: the payload is rebuilt from them, and the vote2 is cast.
#[tokio::test]
async fn test_vote2_is_cast_on_a_payload_rebuilt_after_a_later_decide() {
    let test_data = test_data().await;
    let mut harness = TestHarness::new(NODE).await;
    let owed = &test_data.views[0];

    apply_proposal(&mut harness, owed);
    harness.apply_and_process(owed.cert1_input());
    finish_owed_view_writes(&mut harness).await;
    decide_past_owed_view(&mut harness, &test_data);

    for peer in peers() {
        harness.message(owed.vid_share_broadcast_input(peer));
    }
    expect_owed_vote2(&mut harness).await;
}

/// A payload fetch is answered after a later view is decided: the answer is
/// taken, and the vote2 is cast.
#[tokio::test]
async fn test_vote2_is_cast_on_a_payload_fetched_across_a_later_decide() {
    let test_data = test_data().await;
    let mut harness = TestHarness::new(NODE).await;
    let owed = &test_data.views[0];

    apply_proposal(&mut harness, owed);
    harness.apply_and_process(owed.cert1_input());
    finish_owed_view_writes(&mut harness).await;
    harness
        .coordinator_mut()
        .process_consensus_output(ConsensusOutput::RequestMissingPayload {
            view: owed.view_number,
            payload_commitment: owed.vid_commitment(),
        })
        .expect("the payload is asked for");
    decide_past_owed_view(&mut harness, &test_data);

    // The fetch drew one peer at random; the others' answers are ignored.
    for peer in peers() {
        harness.message(payload_response(owed, peer));
    }
    expect_owed_vote2(&mut harness).await;
}

/// Views `OWED_VIEW` to `DECIDED_VIEW`, in the epochs the harness runs.
async fn test_data() -> TestData {
    let test_data = TestData::new_with_epoch_height(DECIDED_VIEW as usize, 10).await;
    assert_eq!(*test_data.views[0].view_number, OWED_VIEW);
    test_data
}

fn node_key(index: u64) -> BLSPubKey {
    BLSPubKey::generated_from_seed_indexed([0; 32], index).0
}

fn peers() -> impl Iterator<Item = u64> {
    (0..NUM_NODES).filter(|index| *index != NODE)
}

/// Deliver `view`'s proposal with this node's share of it.
fn apply_proposal(harness: &mut TestHarness, view: &TestView) {
    let (proposal, share) = view.proposal_input_consensus(&node_key(NODE));
    harness.apply_and_process(proposal);
    harness.apply_and_process(share);
}

/// Let the owed view's own writes finish, so that its vote2 waits on the
/// payload alone.
async fn finish_owed_view_writes(harness: &mut TestHarness) {
    let view = ViewNumber::new(OWED_VIEW);
    let writes = [
        StorageOutput::Vid(view),
        StorageOutput::Action(view, ActionKind::Vote),
    ];
    harness
        .process_until(|inputs| {
            writes.iter().all(|write| {
                any(
                    inputs,
                    |input| matches!(input, ConsensusInput::Stored(stored) if stored == write),
                )
            })
        })
        .await;
}

/// Decide `DECIDED_VIEW` on its certificates, and every view before it with
/// it, while the vote2 at `OWED_VIEW` still waits.
fn decide_past_owed_view(harness: &mut TestHarness, test_data: &TestData) {
    for view in &test_data.views[1..] {
        apply_proposal(harness, view);
    }
    let decided = test_data.views.last().expect("views");
    harness.apply_and_process(decided.block_reconstructed_input());
    harness.apply_and_process(decided.cert1_input());
    harness.apply_and_process(decided.cert2_input());

    assert_eq!(*decided.view_number, DECIDED_VIEW);
    assert!(
        any(harness.outputs(), |o| decides_view(o, OWED_VIEW)),
        "setup: the later view's Certificate2 decides the owed view"
    );
    assert!(
        !any(harness.outputs(), |o| is_vote2_for_view(o, OWED_VIEW)),
        "setup: the vote2 still waits when the later view is decided"
    );
}

/// `peer`'s answer to a fetch of `view`'s payload.
fn payload_response(view: &TestView, peer: u64) -> Message<TestTypes, Validated> {
    let body = PayloadResponseBody::Payload {
        commitment: view.vid_commitment(),
        data: view.payload.encode().to_vec(),
    };
    Message {
        sender: node_key(peer),
        message_type: MessageType::PayloadFetch(PayloadFetchMessage::Res(Response::new(
            view.view_number,
            body,
        ))),
    }
}

async fn expect_owed_vote2(harness: &mut TestHarness) {
    timeout(
        Duration::from_secs(10),
        harness.process_until_output(|outputs| any(outputs, |o| is_vote2_for_view(o, OWED_VIEW))),
    )
    .await
    .expect("the vote2 behind the decided view is sent");
}
