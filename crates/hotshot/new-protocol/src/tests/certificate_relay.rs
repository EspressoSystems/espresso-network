//! A network whose nodes do not relay certificates.
//!
//! Votes are broadcast, so every node assembles each certificate itself and a
//! relay only repeats it. These tests withhold the relay from some epoch on
//! and check what is left to a node that misses a view's votes: its
//! `Certificate1` arrives in the next proposal, and a block whose
//! `Certificate2` the node never forms is decided with a later one.
//!
//! A run passes when every node decides the target and a quorum decides each
//! view, which one node that fell behind does not prevent. Each test therefore
//! also checks that no node timed out a view. The view timeout is several
//! times the two block delays a node waits for the proposal after the one it
//! missed the votes of.

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
    time::Duration,
};

use hotshot_example_types::node_types::TestTypes;
use hotshot_types::{data::EpochNumber, vote::HasViewNumber};

use crate::{
    message::{ConsensusMessage, MessageType, Unchecked},
    tests::common::runner::{DropInbound, TestRunner},
};

const NUM_NODES: usize = 5;
const VIEW_TIMEOUT: Duration = Duration::from_secs(6);
/// A node that leads none of `BLIND_VIEWS` and not the view after them, so
/// that what it misses never keeps it from proposing.
const BLIND_NODE: usize = 4;
/// Views whose votes `BLIND_NODE` does not receive.
const BLIND_VIEWS: std::ops::RangeInclusive<u64> = 5..=7;

/// The epochs of the relayed certificates that reached any node.
type RelayedEpochs = Arc<Mutex<BTreeSet<EpochNumber>>>;

/// Records the epoch of every relayed certificate a node receives, and drops
/// the messages `blind` names.
fn recording_relays(
    relayed: RelayedEpochs,
    blind: impl Fn(usize, &ConsensusMessage<TestTypes, Unchecked>) -> bool + Send + Sync + 'static,
) -> DropInbound {
    Arc::new(move |node, message| {
        let MessageType::Consensus(message) = &message.message_type else {
            return false;
        };
        let epoch = match message {
            ConsensusMessage::Certificate1(cert, _) => cert.data.epoch,
            ConsensusMessage::Certificate2(cert, _) => Some(cert.data.epoch),
            _ => None,
        };
        relayed.lock().unwrap().extend(epoch);
        blind(node, message)
    })
}

fn assert_no_timeouts(runner: &TestRunner) {
    for (node, timed_out) in runner.node_timeouts().iter().enumerate() {
        assert!(timed_out.is_empty(), "node {node} timed out {timed_out:?}");
    }
}

/// Certificates are relayed up to the first withheld epoch and not from it on,
/// and the epochs without a relay decide as the one with it does.
#[tokio::test(flavor = "multi_thread")]
async fn certificates_are_relayed_until_the_withheld_epoch() {
    let relayed = RelayedEpochs::default();

    let mut runner = TestRunner::builder()
        .num_nodes(NUM_NODES)
        .epoch_height(10)
        .target_decisions(25)
        .view_timeout(VIEW_TIMEOUT)
        .withhold_certificates_from(EpochNumber::new(2))
        .drop_inbound(recording_relays(relayed.clone(), |_, _| false))
        .build();
    runner.run().await.unwrap();
    assert_no_timeouts(&runner);

    assert_eq!(
        *relayed.lock().unwrap(),
        BTreeSet::from([EpochNumber::new(1)])
    );
}

/// A node that receives no vote1 of a view cannot form its `Certificate1`. It
/// takes the certificate from the next proposal, in time to vote there.
#[tokio::test(flavor = "multi_thread")]
async fn node_without_vote1s_follows_by_the_next_proposal() {
    let relayed = RelayedEpochs::default();
    let blind = |node, message: &ConsensusMessage<TestTypes, Unchecked>| {
        node == BLIND_NODE
            && matches!(
                message,
                ConsensusMessage::Vote1(vote) if BLIND_VIEWS.contains(&vote.view_number())
            )
    };

    let mut runner = TestRunner::builder()
        .num_nodes(NUM_NODES)
        .target_decisions(12)
        .view_timeout(VIEW_TIMEOUT)
        .withhold_certificates_from(EpochNumber::genesis())
        .drop_inbound(recording_relays(relayed.clone(), blind))
        .build();
    runner.run().await.unwrap();
    assert_no_timeouts(&runner);

    assert!(relayed.lock().unwrap().is_empty());
}

/// A node that receives no vote2 of a view cannot form its `Certificate2`. It
/// decides the block with the first later one whose `Certificate2` it forms.
#[tokio::test(flavor = "multi_thread")]
async fn node_without_vote2s_decides_with_a_later_block() {
    let relayed = RelayedEpochs::default();
    let blind = |node, message: &ConsensusMessage<TestTypes, Unchecked>| {
        node == BLIND_NODE
            && matches!(
                message,
                ConsensusMessage::Vote2(vote) if BLIND_VIEWS.contains(&vote.view_number())
            )
    };

    let mut runner = TestRunner::builder()
        .num_nodes(NUM_NODES)
        .target_decisions(12)
        .view_timeout(VIEW_TIMEOUT)
        .withhold_certificates_from(EpochNumber::genesis())
        .drop_inbound(recording_relays(relayed.clone(), blind))
        .build();
    runner.run().await.unwrap();
    assert_no_timeouts(&runner);

    assert!(relayed.lock().unwrap().is_empty());
}
