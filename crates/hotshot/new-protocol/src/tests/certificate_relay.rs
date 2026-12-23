//! A network whose nodes do not relay the certificates of SLH-DSA epochs.
//!
//! Votes are broadcast, so every node assembles each certificate itself and a
//! relay only repeats it. A certificate of SLH-DSA signatures holds one for
//! each signer, and is not relayed. The stake tables of these tests name the
//! nodes by their BLS keys in epochs 1 and 2 and by their SLH-DSA keys from
//! [`WITHHELD_EPOCH`] on, and the tests check what is left there to a node
//! that misses a view's votes. In place of a withheld certificate a node
//! broadcasts a hint that it holds it, and a node that could not form the
//! certificate fetches it from a peer that announced it. Should the hint not
//! reach it either, its `Certificate1` still arrives in the next proposal.
//! The `Certificate2` of an epoch's last block, which opens the next epoch,
//! also reaches every node in the `EpochChange` broadcast.
//!
//! A run passes when every node decides the target and a quorum decides each
//! view, which one node that fell behind does not prevent. Each test therefore
//! also checks that no node timed out a view. The view timeout is several
//! times the two block delays a node waits for the proposal after the one it
//! missed the votes of.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    ops::RangeInclusive,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use committable::Commitment;
use hotshot_example_types::node_types::TestTypesDualKey;
use hotshot_types::{
    consensus_pub_key::ConsensusPubKey,
    data::{EpochNumber, ViewNumber},
    traits::signature_key::{SchemeId, SignatureKey},
    vote::HasViewNumber,
};

use crate::{
    message::{
        ConsensusMessage, Message, MessageType, Unchecked,
        certificate::{
            CertificateFetchMessage, CertificateId, CertificateKind, FetchedCertificate,
        },
    },
    tests::common::{
        runner::{DropInbound, NetworkRunner},
        runner_types::RunnerTypes,
    },
};

type DualKeyRunner = NetworkRunner<TestTypesDualKey>;
type WireMessage = Message<TestTypesDualKey, Unchecked>;

const NUM_NODES: usize = 5;
const VIEW_TIMEOUT: Duration = Duration::from_secs(6);
/// Above 5, because an epoch's root is 5 blocks before its boundary.
const EPOCH_HEIGHT: u64 = 10;
/// The first epoch of SLH-DSA keys, whose certificates are withheld, and the
/// earliest the runner switches keys at. No view of these tests fails, so
/// views are blocks: the epoch is views 21 to 30, and its root is view 25.
const WITHHELD_EPOCH: EpochNumber = EpochNumber::new(3);
/// A node that leads none of `BLIND_VIEWS` and not the view after them, so
/// that what it misses never keeps it from proposing. Node `v % 5` leads view
/// `v`.
const BLIND_NODE: usize = 1;
/// Views whose votes do not reach every node: those of `WITHHELD_EPOCH`
/// between its first and its root.
const BLIND_VIEWS: RangeInclusive<u64> = 22..=24;
/// The first view of `WITHHELD_EPOCH`: the first whose certificates are
/// announced and not relayed, and whose hints and requests come under
/// SLH-DSA keys.
const SWITCH_VIEW: u64 = (WITHHELD_EPOCH.u64() - 1) * EPOCH_HEIGHT + 1;
/// The only node that receives the votes of `BLIND_VIEWS` or of
/// `SWITCH_VIEW`, where the others have to fetch the certificate. It leads
/// none of the views that follow one of them, so each of those is led by a
/// node that had to fetch.
const HOLDER: usize = 1;
/// Five views past `BLIND_VIEWS`.
const TARGET_PAST_BLIND_VIEWS: usize = 29;
/// The grace period of the runs in which nobody may ask for a certificate.
/// A node asks when its own tally takes longer than the grace period, and on
/// a busy machine one can take longer than `FETCH_GRACE`. A tally that takes
/// a view timeout fails the run whatever it asks for.
const PATIENT_GRACE: Duration = VIEW_TIMEOUT;

/// What reached any node.
#[derive(Default)]
struct Seen {
    /// The epochs of the relayed certificates.
    relayed: BTreeSet<EpochNumber>,
    /// The epochs of the certificate hints, with the kinds hinted there.
    hinted: HashSet<(EpochNumber, CertificateKind)>,
    /// The certificates asked for and who asked, once for each request.
    requested: Vec<(ConsensusPubKey, CertificateId<TestTypesDualKey>)>,
    /// The certificates sent in answer to a request.
    served: Vec<CertificateId<TestTypesDualKey>>,
    /// How many of those were an epoch root's `Certificate1` with its state
    /// certificate.
    served_epoch_roots: usize,
    /// Who proposed in each view.
    proposers: BTreeMap<ViewNumber, ConsensusPubKey>,
    /// The nodes whose vote2 of a view arrived before any proposal of a
    /// later view did: they cast it while the view lasted.
    timely_vote2s: BTreeMap<ViewNumber, BTreeSet<ConsensusPubKey>>,
}

impl Seen {
    fn record(&mut self, message: &WireMessage) {
        match &message.message_type {
            MessageType::Consensus(consensus) => self.record_consensus(message.sender, consensus),
            MessageType::CertificateFetch(CertificateFetchMessage::Hint(id)) => {
                self.hinted.insert((id.epoch, id.kind));
            },
            MessageType::CertificateFetch(CertificateFetchMessage::Request(id)) => {
                self.requested.push((message.sender, *id))
            },
            MessageType::CertificateFetch(CertificateFetchMessage::Response(certificate)) => {
                self.served.push(certificate.id());
                if matches!(certificate, FetchedCertificate::EpochRootCertificate1(_)) {
                    self.served_epoch_roots += 1;
                }
            },
            _ => {},
        }
    }

    fn record_consensus(
        &mut self,
        sender: ConsensusPubKey,
        message: &ConsensusMessage<TestTypesDualKey, Unchecked>,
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
    blind: impl Fn(usize, &WireMessage) -> bool + Send + Sync + 'static,
) -> DropInbound<TestTypesDualKey> {
    Arc::new(move |node, message| {
        seen.lock().unwrap().record(message);
        blind(node, message)
    })
}

fn is_blind_vote1(message: &WireMessage) -> bool {
    is_vote1_of(&BLIND_VIEWS, message)
}

fn is_vote1_of(views: &RangeInclusive<u64>, message: &WireMessage) -> bool {
    matches!(
        &message.message_type,
        MessageType::Consensus(ConsensusMessage::Vote1(vote))
            if views.contains(&vote.view_number())
    )
}

fn is_vote2_of(views: &RangeInclusive<u64>, message: &WireMessage) -> bool {
    matches!(
        &message.message_type,
        MessageType::Consensus(ConsensusMessage::Vote2(vote))
            if views.contains(&vote.view_number())
    )
}

fn is_hint(message: &WireMessage) -> bool {
    matches!(
        message.message_type,
        MessageType::CertificateFetch(CertificateFetchMessage::Hint(_))
    )
}

/// The key `node` is named by before `WITHHELD_EPOCH`.
fn bls_key(node: usize) -> ConsensusPubKey {
    TestTypesDualKey::node_keys(node).genesis_key
}

/// The key `node` is named by from `WITHHELD_EPOCH` on.
fn slh_dsa_key(node: usize) -> ConsensusPubKey {
    let private_key = TestTypesDualKey::node_keys(node).private_key;
    ConsensusPubKey::from_private_for(&private_key, SchemeId::SlhDsa)
        .expect("a dual-key node holds an SLH-DSA secret")
}

fn assert_no_timeouts(runner: &DualKeyRunner) {
    for (node, timed_out) in runner.node_timeouts().iter().enumerate() {
        assert!(timed_out.is_empty(), "node {node} timed out {timed_out:?}");
    }
}

/// Every epoch before `WITHHELD_EPOCH` relayed certificates, and no epoch
/// from it on did.
fn assert_relayed_until_the_withheld_epoch(seen: &Seen) {
    let relaying: BTreeSet<_> = (1..*WITHHELD_EPOCH).map(EpochNumber::new).collect();
    assert_eq!(seen.relayed, relaying);
}

/// Certificates are relayed up to the first withheld epoch and not from it on,
/// and the epoch without a relay decides as the ones with it do. Hints take
/// the place of the relayed certificates: an epoch that relays sends none, of
/// either kind. Nobody acts on a hint, since every node forms each
/// certificate in time.
#[tokio::test(flavor = "multi_thread")]
async fn certificates_are_relayed_until_the_withheld_epoch() {
    let seen = Arc::<Mutex<Seen>>::default();

    let mut runner = DualKeyRunner::builder()
        .num_nodes(NUM_NODES)
        .epoch_height(EPOCH_HEIGHT)
        .key_switch_epoch(*WITHHELD_EPOCH)
        .target_decisions(25)
        .view_timeout(VIEW_TIMEOUT)
        .cert_fetch_grace(PATIENT_GRACE)
        .drop_inbound(recording(seen.clone(), |_, _| false))
        .build();
    runner.run().await.unwrap();
    assert_no_timeouts(&runner);

    let seen = seen.lock().unwrap();
    assert_relayed_until_the_withheld_epoch(&seen);
    assert!(
        seen.hinted
            .iter()
            .all(|(epoch, _)| *epoch >= WITHHELD_EPOCH),
        "an epoch that relays sent a hint: {:?}",
        seen.hinted
    );
    for kind in [CertificateKind::Certificate1, CertificateKind::Certificate2] {
        assert!(
            seen.hinted.contains(&(WITHHELD_EPOCH, kind)),
            "no {kind:?} hint"
        );
    }
    assert_eq!(seen.requested, [], "a node asked for a certificate");
    assert_eq!(
        seen.served,
        [],
        "a node sent a certificate nobody asked for"
    );
}

/// The vote1s of some views reach one node only, so no other node can form
/// the `Certificate1` of those views. Each fetches it and casts its vote2
/// while the view lasts, and the leader of the next view, which is never the
/// node that had the votes, proposes on the block without a timeout.
#[tokio::test(flavor = "multi_thread")]
async fn nodes_without_vote1s_fetch_the_certificate() {
    fetch_the_certificate1s_of(BLIND_VIEWS).await;
}

/// The same at the first view of `WITHHELD_EPOCH`. The certificate of the
/// view before it was relayed under BLS keys, and this is the first that a
/// node has to ask for, of a peer it knows by its SLH-DSA key only from this
/// epoch on.
#[tokio::test(flavor = "multi_thread")]
async fn nodes_without_vote1s_fetch_the_first_withheld_certificate() {
    fetch_the_certificate1s_of(SWITCH_VIEW..=SWITCH_VIEW).await;
}

/// Run with the vote1s of `views` reaching `HOLDER` only, and check that the
/// others asked for each `Certificate1` under their SLH-DSA keys, in time.
async fn fetch_the_certificate1s_of(views: RangeInclusive<u64>) {
    let seen = Arc::<Mutex<Seen>>::default();
    let blind = {
        let views = views.clone();
        move |node, message: &WireMessage| node != HOLDER && is_vote1_of(&views, message)
    };

    let mut runner = DualKeyRunner::builder()
        .num_nodes(NUM_NODES)
        .epoch_height(EPOCH_HEIGHT)
        .key_switch_epoch(*WITHHELD_EPOCH)
        .target_decisions(TARGET_PAST_BLIND_VIEWS)
        .view_timeout(VIEW_TIMEOUT)
        .drop_inbound(recording(seen.clone(), blind))
        .build();
    runner.run().await.unwrap();
    assert_no_timeouts(&runner);

    let seen = seen.lock().unwrap();
    assert_relayed_until_the_withheld_epoch(&seen);
    let everyone: BTreeSet<_> = (0..NUM_NODES).map(slh_dsa_key).collect();
    let mut others = everyone.clone();
    others.remove(&slh_dsa_key(HOLDER));
    for view in views.map(ViewNumber::new) {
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
    /// The root of `WITHHELD_EPOCH`, five blocks before its last, and the
    /// view it is proposed in.
    const ROOT: u64 = 25;
    /// The only node that receives the vote1s of `ROOT`. It leads the root's
    /// view and not the next, which a node that had to fetch leads.
    const ROOT_HOLDER: usize = 0;

    let seen = Arc::<Mutex<Seen>>::default();
    let blind = |node, message: &WireMessage| {
        node != ROOT_HOLDER
            && matches!(
                &message.message_type,
                MessageType::Consensus(ConsensusMessage::Vote1(vote))
                    if *vote.view_number() == ROOT
            )
    };

    let mut runner = DualKeyRunner::builder()
        .num_nodes(NUM_NODES)
        .epoch_height(EPOCH_HEIGHT)
        .key_switch_epoch(*WITHHELD_EPOCH)
        .target_decisions(TARGET_PAST_BLIND_VIEWS)
        .view_timeout(VIEW_TIMEOUT)
        .drop_inbound(recording(seen.clone(), blind))
        .build();
    runner.run().await.unwrap();
    assert_no_timeouts(&runner);

    let seen = seen.lock().unwrap();
    assert_relayed_until_the_withheld_epoch(&seen);
    let root = ViewNumber::new(ROOT);
    let mut others: BTreeSet<_> = (0..NUM_NODES).map(slh_dsa_key).collect();
    others.remove(&slh_dsa_key(ROOT_HOLDER));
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
    let blind = |node, message: &WireMessage| {
        node == BLIND_NODE && (is_blind_vote1(message) || is_hint(message))
    };

    let mut runner = DualKeyRunner::builder()
        .num_nodes(NUM_NODES)
        .epoch_height(EPOCH_HEIGHT)
        .key_switch_epoch(*WITHHELD_EPOCH)
        .target_decisions(TARGET_PAST_BLIND_VIEWS)
        .view_timeout(VIEW_TIMEOUT)
        .cert_fetch_grace(PATIENT_GRACE)
        .drop_inbound(recording(seen.clone(), blind))
        .build();
    runner.run().await.unwrap();
    assert_no_timeouts(&runner);

    let seen = seen.lock().unwrap();
    assert_relayed_until_the_withheld_epoch(&seen);
    assert_eq!(seen.requested, [], "a node asked for a certificate");
}

/// The vote2s of some views reach one node only, so no other node can form
/// the `Certificate2` of those views. Each fetches it from the one that holds
/// it, and decides the view with it rather than with a later certificate.
#[tokio::test(flavor = "multi_thread")]
async fn nodes_without_vote2s_fetch_the_certificate() {
    fetch_the_certificate2s_of(BLIND_VIEWS).await;
}

/// The same at the first view of `WITHHELD_EPOCH`, as for its `Certificate1`.
#[tokio::test(flavor = "multi_thread")]
async fn nodes_without_vote2s_fetch_the_first_withheld_certificate() {
    fetch_the_certificate2s_of(SWITCH_VIEW..=SWITCH_VIEW).await;
}

/// Run with the vote2s of `views` reaching `HOLDER` only, and check that the
/// others asked for each `Certificate2` under their SLH-DSA keys and that
/// every node decided each view with it.
async fn fetch_the_certificate2s_of(views: RangeInclusive<u64>) {
    let seen = Arc::<Mutex<Seen>>::default();
    let blind = {
        let views = views.clone();
        move |node, message: &WireMessage| node != HOLDER && is_vote2_of(&views, message)
    };

    let mut runner = DualKeyRunner::builder()
        .num_nodes(NUM_NODES)
        .epoch_height(EPOCH_HEIGHT)
        .key_switch_epoch(*WITHHELD_EPOCH)
        .target_decisions(TARGET_PAST_BLIND_VIEWS)
        .view_timeout(VIEW_TIMEOUT)
        .drop_inbound(recording(seen.clone(), blind))
        .build();
    runner.run().await.unwrap();
    assert_no_timeouts(&runner);

    let requested = {
        let seen = seen.lock().unwrap();
        assert_relayed_until_the_withheld_epoch(&seen);
        seen.requested.clone()
    };
    let mut others: BTreeSet<_> = (0..NUM_NODES).map(slh_dsa_key).collect();
    others.remove(&slh_dsa_key(HOLDER));
    for view in views.map(ViewNumber::new) {
        let fetched_by: BTreeSet<_> = requested
            .iter()
            .filter(|(_, id)| id.kind == CertificateKind::Certificate2 && id.view == view)
            .map(|(requester, _)| *requester)
            .collect();
        assert_eq!(
            fetched_by, others,
            "who asked for the Certificate2 of {view}"
        );
        // The runner stores the certificate a node decides with under the
        // newest view decided, so a view decided with a later certificate
        // has none.
        for (node, storage) in runner.node_storages().iter().enumerate() {
            let decided_with = storage.cert2(view).await.map(|cert2| cert2.view_number());
            assert_eq!(decided_with, Some(view), "node {node}");
        }
    }
}

/// A hint for a certificate nobody holds costs the request it draws and
/// nothing else: no answer comes, and the node keeps up with the others.
///
/// The node gets the hint before it starts, so the hint names a view of the
/// first epoch and comes under a BLS key. The run goes on into
/// `WITHHELD_EPOCH`, where the node fetches as the others do. A node whose
/// own tally is late asks for a certificate there, which this test allows:
/// the request for the false hint must come within `FETCH_GRACE`, before the
/// view it names is decided, so the run cannot wait `PATIENT_GRACE`.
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
        sender: bls_key(1),
        message_type: MessageType::CertificateFetch(CertificateFetchMessage::Hint(nowhere)),
    };

    let mut runner = DualKeyRunner::builder()
        .num_nodes(NUM_NODES)
        .epoch_height(EPOCH_HEIGHT)
        .key_switch_epoch(*WITHHELD_EPOCH)
        .target_decisions(25)
        .view_timeout(VIEW_TIMEOUT)
        .initial_messages([(0, vec![false_hint])].into())
        .drop_inbound(recording(seen.clone(), |_, _| false))
        .build();
    runner.run().await.unwrap();
    assert_no_timeouts(&runner);

    let seen = seen.lock().unwrap();
    assert!(
        seen.hinted.contains(&(WITHHELD_EPOCH, nowhere.kind)),
        "setup: the run reaches the epoch whose certificates are announced"
    );
    let asked_for_nowhere: Vec<_> = seen
        .requested
        .iter()
        .filter(|(_, id)| *id == nowhere)
        .map(|(requester, _)| *requester)
        .collect();
    assert_eq!(asked_for_nowhere, [bls_key(0)]);
    let answer = seen
        .served
        .iter()
        .find(|id| id.kind == nowhere.kind && id.view == nowhere.view);
    assert_eq!(answer, None, "a certificate nobody holds was served");
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BoundarySource {
    EpochChange,
    Fetch,
}

/// Node 1 leads the first view after the switch epoch (view 31).
const OPENING_LEADER: usize = 1;

/// Isolate the two ways to obtain the boundary certificate before the next
/// proposal. Either one can mask a regression in the other.
async fn cross_the_boundary_without_its_vote2s(blind_node: usize, source: BoundarySource) {
    const LAST_VIEW: u64 = WITHHELD_EPOCH.u64() * EPOCH_HEIGHT;

    let seen = Arc::<Mutex<Seen>>::default();
    let missed = Arc::new(AtomicUsize::new(0));
    let blind = {
        let missed = missed.clone();
        move |node, message: &WireMessage| {
            if node != blind_node {
                return false;
            }
            match &message.message_type {
                MessageType::Consensus(ConsensusMessage::Vote2(vote))
                    if *vote.view_number() == LAST_VIEW =>
                {
                    missed.fetch_add(1, Ordering::Relaxed);
                    true
                },
                MessageType::CertificateFetch(CertificateFetchMessage::Hint(id))
                    if id.kind == CertificateKind::Certificate2 && *id.view == LAST_VIEW =>
                {
                    source == BoundarySource::EpochChange
                },
                MessageType::Consensus(ConsensusMessage::EpochChange(change))
                    if *change.cert2.view_number() == LAST_VIEW =>
                {
                    source == BoundarySource::Fetch
                },
                _ => false,
            }
        }
    };

    let mut runner = DualKeyRunner::builder()
        .num_nodes(NUM_NODES)
        .epoch_height(EPOCH_HEIGHT)
        .key_switch_epoch(*WITHHELD_EPOCH)
        .target_decisions(LAST_VIEW as usize + 5)
        .view_timeout(VIEW_TIMEOUT)
        .drop_inbound(recording(seen.clone(), blind))
        .build();
    runner.run().await.unwrap();
    assert_no_timeouts(&runner);

    let seen = seen.lock().unwrap();
    assert_relayed_until_the_withheld_epoch(&seen);
    let blind_key = slh_dsa_key(blind_node);
    let requested = seen.requested.iter().any(|(peer, id)| {
        *peer == blind_key && id.kind == CertificateKind::Certificate2 && *id.view == LAST_VIEW
    });
    assert_eq!(requested, source == BoundarySource::Fetch);
    assert!(
        missed.load(Ordering::Relaxed) > 0,
        "node {blind_node} was sent no vote2 of view {LAST_VIEW} to miss"
    );
}

/// A node that receives no vote2 of an epoch's last block still enters the
/// next epoch with the others.
#[tokio::test(flavor = "multi_thread")]
async fn node_without_the_last_vote2s_crosses_the_epoch_boundary() {
    /// Leads neither the last view of `WITHHELD_EPOCH` nor the one after.
    const FOLLOWER: usize = 4;
    cross_the_boundary_without_its_vote2s(FOLLOWER, BoundarySource::EpochChange).await;
}

/// The opening leader needs the boundary certificate to propose, so it
/// cannot learn it from the first proposal of the next epoch.
#[tokio::test(flavor = "multi_thread")]
async fn leader_without_the_last_vote2s_opens_the_next_epoch() {
    cross_the_boundary_without_its_vote2s(OPENING_LEADER, BoundarySource::EpochChange).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn opening_leader_fetches_the_boundary_certificate_without_epoch_change() {
    cross_the_boundary_without_its_vote2s(OPENING_LEADER, BoundarySource::Fetch).await;
}
