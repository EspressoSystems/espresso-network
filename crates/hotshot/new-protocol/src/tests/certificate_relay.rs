//! A network whose nodes do not relay certificates.
//!
//! Votes are broadcast, so every node assembles each certificate itself and a
//! relay only repeats it. These tests withhold the relay from some epoch on
//! and check what is left to a node that misses a view's votes: its
//! `Certificate1` arrives in the next proposal, and a block whose
//! `Certificate2` the node never forms is decided with a later one. In place
//! of a withheld `Certificate2`, a node broadcasts a hint that it holds it.
//! The last block of an epoch is the exception: its `Certificate2` opens the
//! next epoch, and reaches such a node in the `EpochChange` broadcast.
//!
//! A run passes when every node decides the target and a quorum decides each
//! view, which one node that fell behind does not prevent. Each test therefore
//! also checks that no node timed out a view. The view timeout is several
//! times the two block delays a node waits for the proposal after the one it
//! missed the votes of.

use std::{
    collections::BTreeSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use hotshot_example_types::node_types::TestTypes;
use hotshot_types::{data::EpochNumber, vote::HasViewNumber};

use crate::{
    message::{ConsensusMessage, MessageType, Unchecked, certificate::CertificateFetchMessage},
    tests::common::runner::{DropInbound, TestRunner},
};

const NUM_NODES: usize = 5;
const VIEW_TIMEOUT: Duration = Duration::from_secs(6);
/// A node that leads none of `BLIND_VIEWS` and not the view after them, so
/// that what it misses never keeps it from proposing.
const BLIND_NODE: usize = 4;
/// Views whose votes `BLIND_NODE` does not receive.
const BLIND_VIEWS: std::ops::RangeInclusive<u64> = 5..=7;

/// What reached any node, by epoch.
#[derive(Default)]
struct Seen {
    /// The epochs of the relayed certificates.
    relayed: BTreeSet<EpochNumber>,
    /// The epochs of the certificate hints.
    hinted: BTreeSet<EpochNumber>,
}

/// Records the epoch of every relayed certificate and of every hint a node
/// receives, and drops the messages `blind` names.
fn recording(
    seen: Arc<Mutex<Seen>>,
    blind: impl Fn(usize, &ConsensusMessage<TestTypes, Unchecked>) -> bool + Send + Sync + 'static,
) -> DropInbound {
    Arc::new(move |node, message| {
        let message = match &message.message_type {
            MessageType::Consensus(message) => message,
            MessageType::CertificateFetch(CertificateFetchMessage::Hint(id)) => {
                seen.lock().unwrap().hinted.insert(id.epoch);
                return false;
            },
            _ => return false,
        };
        let epoch = match message {
            ConsensusMessage::Certificate1(cert, _) => cert.data.epoch,
            ConsensusMessage::Certificate2(cert, _) => Some(cert.data.epoch),
            _ => None,
        };
        seen.lock().unwrap().relayed.extend(epoch);
        blind(node, message)
    })
}

fn assert_no_timeouts(runner: &TestRunner) {
    for (node, timed_out) in runner.node_timeouts().iter().enumerate() {
        assert!(timed_out.is_empty(), "node {node} timed out {timed_out:?}");
    }
}

/// Certificates are relayed up to the first withheld epoch and not from it on,
/// and the epochs without a relay decide as the one with it does. Hints take
/// the place of the relayed `Certificate2`: an epoch that relays sends none.
#[tokio::test(flavor = "multi_thread")]
async fn certificates_are_relayed_until_the_withheld_epoch() {
    let seen = Arc::<Mutex<Seen>>::default();

    let mut runner = TestRunner::builder()
        .num_nodes(NUM_NODES)
        .epoch_height(10)
        .target_decisions(25)
        .view_timeout(VIEW_TIMEOUT)
        .withhold_certificates_from(EpochNumber::new(2))
        .drop_inbound(recording(seen.clone(), |_, _| false))
        .build();
    runner.run().await.unwrap();
    assert_no_timeouts(&runner);

    let seen = seen.lock().unwrap();
    assert_eq!(seen.relayed, BTreeSet::from([EpochNumber::new(1)]));
    assert_eq!(
        seen.hinted.first(),
        Some(&EpochNumber::new(2)),
        "hints start with the first withheld epoch"
    );
}

/// A node that receives no vote1 of a view cannot form its `Certificate1`. It
/// takes the certificate from the next proposal, in time to vote there.
#[tokio::test(flavor = "multi_thread")]
async fn node_without_vote1s_follows_by_the_next_proposal() {
    let seen = Arc::<Mutex<Seen>>::default();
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
        .drop_inbound(recording(seen.clone(), blind))
        .build();
    runner.run().await.unwrap();
    assert_no_timeouts(&runner);

    assert!(seen.lock().unwrap().relayed.is_empty());
}

/// A node that receives no vote2 of a view cannot form its `Certificate2`. It
/// decides the block with the first later one whose `Certificate2` it forms.
#[tokio::test(flavor = "multi_thread")]
async fn node_without_vote2s_decides_with_a_later_block() {
    let seen = Arc::<Mutex<Seen>>::default();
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
        .drop_inbound(recording(seen.clone(), blind))
        .build();
    runner.run().await.unwrap();
    assert_no_timeouts(&runner);

    assert!(seen.lock().unwrap().relayed.is_empty());
}

/// Runs a network past the first epoch boundary with `blind_node` receiving
/// no vote2 of the epoch's last block.
///
/// The node cannot form that block's `Certificate2`, which the first block of
/// the next epoch carries. The nodes that decide the last block broadcast the
/// certificate in the `EpochChange`, which is not withheld.
async fn cross_the_boundary_without_its_vote2s(blind_node: usize) {
    /// The last block of the first epoch, and the view it is proposed in.
    const EPOCH_HEIGHT: u64 = 10;

    let seen = Arc::<Mutex<Seen>>::default();
    let missed = Arc::new(AtomicUsize::new(0));
    let blind = {
        let missed = missed.clone();
        move |node, message: &ConsensusMessage<TestTypes, Unchecked>| {
            let blind = node == blind_node
                && matches!(
                    message,
                    ConsensusMessage::Vote2(vote) if *vote.view_number() == EPOCH_HEIGHT
                );
            if blind {
                missed.fetch_add(1, Ordering::Relaxed);
            }
            blind
        }
    };

    let mut runner = TestRunner::builder()
        .num_nodes(NUM_NODES)
        .epoch_height(EPOCH_HEIGHT)
        .target_decisions(15)
        .view_timeout(VIEW_TIMEOUT)
        .withhold_certificates_from(EpochNumber::genesis())
        .drop_inbound(recording(seen.clone(), blind))
        .build();
    runner.run().await.unwrap();
    assert_no_timeouts(&runner);

    assert!(seen.lock().unwrap().relayed.is_empty());
    assert!(
        missed.load(Ordering::Relaxed) > 0,
        "node {blind_node} was sent no vote2 of view {EPOCH_HEIGHT} to miss"
    );
}

/// A node that receives no vote2 of an epoch's last block still enters the
/// next epoch with the others.
#[tokio::test(flavor = "multi_thread")]
async fn node_without_the_last_vote2s_crosses_the_epoch_boundary() {
    cross_the_boundary_without_its_vote2s(BLIND_NODE).await;
}

/// The leader of the next epoch's first view proposes only with the last
/// block's `Certificate2`. With no vote2 of that block, the `EpochChange` is
/// its one source of the certificate.
#[tokio::test(flavor = "multi_thread")]
async fn leader_without_the_last_vote2s_opens_the_next_epoch() {
    /// Leads view 11, the first of the second epoch.
    const OPENING_LEADER: usize = 1;
    cross_the_boundary_without_its_vote2s(OPENING_LEADER).await;
}
