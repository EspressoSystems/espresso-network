//! A network whose nodes do not relay certificates.
//!
//! Votes are broadcast, so every node assembles each certificate itself and a
//! relay only repeats it. These tests withhold the relay from some epoch on
//! and check what is left to a node that misses a view's votes: its
//! `Certificate1` arrives in the next proposal, or from its peers where that
//! proposal or the `Certificate2` is overdue, and a block whose `Certificate2`
//! the node never forms is decided with a later one.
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
/// `BLIND_NODE` and one more, without which the rest are one vote2 short of a
/// `Certificate2`.
const BLIND_NODES: [usize; 2] = [3, BLIND_NODE];
/// The view before one `BLIND_NODE` leads. Without its vote1s the node cannot
/// form the certificate it proposes on.
const VIEW_BEFORE_LEADING: u64 = 8;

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

/// A leader that receives no vote1 of the view before its own cannot form the
/// `Certificate1` it proposes on, and no proposal brings it one. Its peers
/// form the `Certificate2` without it, and broadcast the `Certificate1` once
/// its proposal is overdue, in time for it to propose. Without that it gets
/// the certificate only by timing out the view before.
#[tokio::test(flavor = "multi_thread")]
async fn leader_without_vote1s_proposes_on_a_certificate_from_its_peers() {
    let relayed = RelayedEpochs::default();
    let blind = |node, message: &ConsensusMessage<TestTypes, Unchecked>| {
        node == BLIND_NODE
            && matches!(
                message,
                ConsensusMessage::Vote1(vote) if *vote.view_number() == VIEW_BEFORE_LEADING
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

    assert_eq!(relayed.lock().unwrap().len(), 1);
}

/// The same with a second node without the vote1s, which leaves the others'
/// vote2s short of a `Certificate2` as well.
#[tokio::test(flavor = "multi_thread")]
async fn nodes_without_vote1s_get_a_certificate_no_certificate2_followed() {
    let relayed = RelayedEpochs::default();
    let blind = |node, message: &ConsensusMessage<TestTypes, Unchecked>| {
        BLIND_NODES.contains(&node)
            && matches!(
                message,
                ConsensusMessage::Vote1(vote) if *vote.view_number() == VIEW_BEFORE_LEADING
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

    assert_eq!(relayed.lock().unwrap().len(), 1);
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
