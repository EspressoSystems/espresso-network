//! A network whose nodes do not relay certificates.
//!
//! Votes are broadcast, so every node assembles each certificate itself and a
//! relay only repeats it. These tests withhold the relay from some epoch on
//! and check what is left to a node that misses a view's votes. In place of a
//! withheld certificate a node broadcasts a hint that it holds it, and a node
//! that could not form the certificate fetches it from a peer that announced
//! it. Should the hint not reach it either, its `Certificate1` still arrives
//! in the next proposal. The `Certificate2` of an epoch's last block, which
//! opens the next epoch, also reaches every node in the `EpochChange`
//! broadcast.
//!
//! A run passes when every node decides the target and a quorum decides each
//! view, which one node that fell behind does not prevent. Each test therefore
//! also checks that no node timed out a view. The view timeout is several
//! times the two block delays a node waits for the proposal after the one it
//! missed the votes of.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use committable::Commitment;
use hotshot_example_types::node_types::TestTypes;
use hotshot_types::{
    data::{EpochNumber, ViewNumber},
    signature_key::BLSPubKey,
    traits::signature_key::SignatureKey,
    vote::HasViewNumber,
};

use crate::{
    message::{
        ConsensusMessage, Message, MessageType, Unchecked,
        certificate::{
            CertificateFetchMessage, CertificateId, CertificateKind, FetchedCertificate,
        },
    },
    tests::common::runner::{DropInbound, TestRunner},
};

const NUM_NODES: usize = 5;
const VIEW_TIMEOUT: Duration = Duration::from_secs(6);
/// A node that leads none of `BLIND_VIEWS` and not the view after them, so
/// that what it misses never keeps it from proposing.
const BLIND_NODE: usize = 4;
/// Views whose votes do not reach every node.
const BLIND_VIEWS: std::ops::RangeInclusive<u64> = 5..=7;
/// The only node that receives the votes of `BLIND_VIEWS`, where the others
/// have to fetch the certificate. It leads none of the views that follow one
/// of them, so each of those is led by a node that had to fetch.
const HOLDER: usize = 0;

/// What reached any node.
#[derive(Default)]
struct Seen {
    /// The epochs of the relayed certificates.
    relayed: BTreeSet<EpochNumber>,
    /// The epochs of the certificate hints, with the kinds hinted there.
    hinted: HashSet<(EpochNumber, CertificateKind)>,
    /// The certificates asked for and who asked, once for each request.
    requested: Vec<(BLSPubKey, CertificateId<TestTypes>)>,
    /// The number of certificates sent in answer to a request.
    served: usize,
    /// How many of those were an epoch root's `Certificate1` with its state
    /// certificate.
    served_epoch_roots: usize,
    /// Who proposed in each view.
    proposers: BTreeMap<ViewNumber, BLSPubKey>,
    /// The nodes whose vote2 of a view arrived before any proposal of a
    /// later view did: they cast it while the view lasted.
    timely_vote2s: BTreeMap<ViewNumber, BTreeSet<BLSPubKey>>,
}

impl Seen {
    fn record(&mut self, message: &Message<TestTypes, Unchecked>) {
        match &message.message_type {
            MessageType::Consensus(consensus) => self.record_consensus(message.sender, consensus),
            MessageType::CertificateFetch(CertificateFetchMessage::Hint(id)) => {
                self.hinted.insert((id.epoch, id.kind));
            },
            MessageType::CertificateFetch(CertificateFetchMessage::Request(id)) => {
                self.requested.push((message.sender, *id))
            },
            MessageType::CertificateFetch(CertificateFetchMessage::Response(certificate)) => {
                self.served += 1;
                if matches!(certificate, FetchedCertificate::EpochRootCertificate1(_)) {
                    self.served_epoch_roots += 1;
                }
            },
            _ => {},
        }
    }

    fn record_consensus(
        &mut self,
        sender: BLSPubKey,
        message: &ConsensusMessage<TestTypes, Unchecked>,
    ) {
        match message {
            ConsensusMessage::Certificate1(cert, _) => self.relayed.extend(cert.data.epoch),
            ConsensusMessage::Certificate2(cert, _) => {
                self.relayed.insert(cert.data.epoch);
            },
            ConsensusMessage::Proposal(proposal) => {
                let view = proposal.proposal.data.view_number;
                self.proposers.entry(view).or_insert(sender);
            },
            ConsensusMessage::Vote2(vote) => {
                let view = vote.view_number();
                if self.proposers.range(view + 1..).next().is_none() {
                    self.timely_vote2s.entry(view).or_default().insert(sender);
                }
            },
            _ => {},
        }
    }
}

/// Records what a node receives, and drops the messages `blind` names.
fn recording(
    seen: Arc<Mutex<Seen>>,
    blind: impl Fn(usize, &Message<TestTypes, Unchecked>) -> bool + Send + Sync + 'static,
) -> DropInbound {
    Arc::new(move |node, message| {
        seen.lock().unwrap().record(message);
        blind(node, message)
    })
}

fn is_blind_vote1(message: &Message<TestTypes, Unchecked>) -> bool {
    matches!(
        &message.message_type,
        MessageType::Consensus(ConsensusMessage::Vote1(vote))
            if BLIND_VIEWS.contains(&vote.view_number())
    )
}

fn is_blind_vote2(message: &Message<TestTypes, Unchecked>) -> bool {
    matches!(
        &message.message_type,
        MessageType::Consensus(ConsensusMessage::Vote2(vote))
            if BLIND_VIEWS.contains(&vote.view_number())
    )
}

fn is_hint(message: &Message<TestTypes, Unchecked>) -> bool {
    matches!(
        message.message_type,
        MessageType::CertificateFetch(CertificateFetchMessage::Hint(_))
    )
}

fn node_key(node: usize) -> BLSPubKey {
    BLSPubKey::generated_from_seed_indexed([0; 32], node as u64).0
}

fn assert_no_timeouts(runner: &TestRunner) {
    for (node, timed_out) in runner.node_timeouts().iter().enumerate() {
        assert!(timed_out.is_empty(), "node {node} timed out {timed_out:?}");
    }
}

/// Certificates are relayed up to the first withheld epoch and not from it on,
/// and the epochs without a relay decide as the one with it does. Hints take
/// the place of the relayed certificates: an epoch that relays sends none, of
/// either kind. Nobody acts on a hint, since every node forms each
/// certificate in time.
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
    let withheld = EpochNumber::new(2);
    assert_eq!(seen.relayed, BTreeSet::from([EpochNumber::new(1)]));
    assert!(
        seen.hinted.iter().all(|(epoch, _)| *epoch >= withheld),
        "an epoch that relays sent a hint: {:?}",
        seen.hinted
    );
    for kind in [CertificateKind::Certificate1, CertificateKind::Certificate2] {
        assert!(seen.hinted.contains(&(withheld, kind)), "no {kind:?} hint");
    }
    assert_eq!(seen.requested, [], "a node asked for a certificate");
    assert_eq!(seen.served, 0);
}

/// The vote1s of some views reach one node only, so no other node can form
/// the `Certificate1` of those views. Each fetches it and casts its vote2
/// while the view lasts, and the leader of the next view, which is never the
/// node that had the votes, proposes on the block without a timeout.
#[tokio::test(flavor = "multi_thread")]
async fn nodes_without_vote1s_fetch_the_certificate() {
    let seen = Arc::<Mutex<Seen>>::default();
    let blind =
        |node, message: &Message<TestTypes, Unchecked>| node != HOLDER && is_blind_vote1(message);

    let mut runner = TestRunner::builder()
        .num_nodes(NUM_NODES)
        .target_decisions(12)
        .view_timeout(VIEW_TIMEOUT)
        .withhold_certificates_from(EpochNumber::genesis())
        .drop_inbound(recording(seen.clone(), blind))
        .build();
    runner.run().await.unwrap();
    assert_no_timeouts(&runner);

    let seen = seen.lock().unwrap();
    assert!(seen.relayed.is_empty());
    let everyone: BTreeSet<_> = (0..NUM_NODES).map(node_key).collect();
    let mut others = everyone.clone();
    others.remove(&node_key(HOLDER));
    for view in BLIND_VIEWS.map(ViewNumber::new) {
        let fetched_by: BTreeSet<_> = seen
            .requested
            .iter()
            .filter(|(_, id)| id.kind == CertificateKind::Certificate1 && id.view == view)
            .map(|(requester, _)| *requester)
            .collect();
        assert_eq!(
            fetched_by, others,
            "who asked for the Certificate1 of {view}"
        );
        assert_eq!(
            seen.timely_vote2s.get(&view),
            Some(&everyone),
            "who cast a vote2 while {view} lasted"
        );
        assert!(
            others.contains(&seen.proposers[&(view + 1)]),
            "setup: the node that had the vote1s leads the view after {view}"
        );
    }
}

/// The vote1s of an epoch's root block reach one node only. The others fetch
/// its `Certificate1` together with the light-client state certificate the
/// next block carries, so the leader of the next view, which had to fetch,
/// proposes on the root without a timeout.
#[tokio::test(flavor = "multi_thread")]
async fn nodes_without_root_vote1s_fetch_its_state_certificate() {
    const EPOCH_HEIGHT: u64 = 10;
    /// The root of the first epoch, five blocks before its last, and the view
    /// it is proposed in.
    const ROOT: u64 = 5;

    let seen = Arc::<Mutex<Seen>>::default();
    let blind = |node, message: &Message<TestTypes, Unchecked>| {
        node != HOLDER
            && matches!(
                &message.message_type,
                MessageType::Consensus(ConsensusMessage::Vote1(vote))
                    if *vote.view_number() == ROOT
            )
    };

    let mut runner = TestRunner::builder()
        .num_nodes(NUM_NODES)
        .epoch_height(EPOCH_HEIGHT)
        .target_decisions(12)
        .view_timeout(VIEW_TIMEOUT)
        .withhold_certificates_from(EpochNumber::genesis())
        .drop_inbound(recording(seen.clone(), blind))
        .build();
    runner.run().await.unwrap();
    assert_no_timeouts(&runner);

    let seen = seen.lock().unwrap();
    let root = ViewNumber::new(ROOT);
    let mut others: BTreeSet<_> = (0..NUM_NODES).map(node_key).collect();
    others.remove(&node_key(HOLDER));
    let fetched_by: BTreeSet<_> = seen
        .requested
        .iter()
        .filter(|(_, id)| id.kind == CertificateKind::Certificate1 && id.view == root)
        .map(|(requester, _)| *requester)
        .collect();
    assert_eq!(fetched_by, others, "who asked for the root's Certificate1");
    assert!(
        seen.served_epoch_roots >= others.len(),
        "{} answers carried the state certificate",
        seen.served_epoch_roots
    );
    assert!(
        others.contains(&seen.proposers[&(root + 1)]),
        "setup: the node that had the vote1s leads the view after the root"
    );
}

/// A node that receives neither the vote1s of a view nor the hints for its
/// `Certificate1` cannot form the certificate and does not know whom to ask.
/// It takes the certificate from the next proposal, in time to vote there.
#[tokio::test(flavor = "multi_thread")]
async fn node_without_vote1s_or_hints_follows_by_the_next_proposal() {
    let seen = Arc::<Mutex<Seen>>::default();
    let blind = |node, message: &Message<TestTypes, Unchecked>| {
        node == BLIND_NODE && (is_blind_vote1(message) || is_hint(message))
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

    let seen = seen.lock().unwrap();
    assert!(seen.relayed.is_empty());
    assert_eq!(seen.requested, [], "a node asked for a certificate");
}

/// The vote2s of some views reach one node only, so no other node can form
/// the `Certificate2` of those views. Each fetches it from the one that holds
/// it, and decides the view with it rather than with a later certificate.
#[tokio::test(flavor = "multi_thread")]
async fn nodes_without_vote2s_fetch_the_certificate() {
    let seen = Arc::<Mutex<Seen>>::default();
    let blind =
        |node, message: &Message<TestTypes, Unchecked>| node != HOLDER && is_blind_vote2(message);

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
    // The runner stores the certificate a node decides with under the newest
    // view decided, so a view decided with a later certificate has none.
    for (node, storage) in runner.node_storages().iter().enumerate() {
        for view in BLIND_VIEWS.map(ViewNumber::new) {
            let decided_with = storage.cert2(view).await.map(|cert2| cert2.view_number());
            assert_eq!(decided_with, Some(view), "node {node}");
        }
    }
}

/// A hint for a certificate nobody holds costs the request it draws and
/// nothing else: no answer comes, and the node keeps up with the others.
#[tokio::test(flavor = "multi_thread")]
async fn false_hint_costs_one_request() {
    let seen = Arc::<Mutex<Seen>>::default();
    let nowhere = CertificateId {
        kind: CertificateKind::Certificate2,
        view: ViewNumber::new(3),
        epoch: EpochNumber::genesis(),
        leaf_commit: Commitment::from_raw([7; 32]),
    };
    let false_hint = Message {
        sender: node_key(1),
        message_type: MessageType::CertificateFetch(CertificateFetchMessage::Hint(nowhere)),
    };

    let mut runner = TestRunner::builder()
        .num_nodes(NUM_NODES)
        .target_decisions(12)
        .view_timeout(VIEW_TIMEOUT)
        .withhold_certificates_from(EpochNumber::genesis())
        .initial_messages([(0, vec![false_hint])].into())
        .drop_inbound(recording(seen.clone(), |_, _| false))
        .build();
    runner.run().await.unwrap();
    assert_no_timeouts(&runner);

    let seen = seen.lock().unwrap();
    assert_eq!(seen.requested, [(node_key(0), nowhere)]);
    assert_eq!(seen.served, 0);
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
        move |node, message: &Message<TestTypes, Unchecked>| {
            let blind = node == blind_node
                && matches!(
                    &message.message_type,
                    MessageType::Consensus(ConsensusMessage::Vote2(vote))
                        if *vote.view_number() == EPOCH_HEIGHT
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
