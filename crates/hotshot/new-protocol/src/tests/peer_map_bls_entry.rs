//! A node past the key switch keeps each member's BLS key in its peer map.
//!
//! From the first SLH-DSA epoch, stake tables name validators by their SLH-DSA
//! keys, so the peer window of an epoch past the switch holds no BLS key. A
//! node that is still in a BLS epoch (it started from genesis, or it is back
//! from an outage) names its messages by its BLS key. So a node past the switch
//! also lists each member under the BLS key of its validator record, on the
//! x25519 key and address of the member's SLH-DSA key. Then it accepts the
//! messages of a node behind the switch, and it can reply to them.

use std::{
    collections::HashSet,
    marker::PhantomData,
    net::Ipv4Addr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use committable::{Commitment, Committable};
use hotshot_example_types::{
    membership::fetcher::ExternalMessage, node_types::TestTypesDualKey, storage_types::TestStorage,
};
use hotshot_metrics::NoMetrics;
use hotshot_types::{
    PeerConnectInfo,
    addr::NetAddr,
    consensus_pub_key::ConsensusPubKey,
    consensus_signature::ConsensusPrivKey,
    data::{EpochNumber, ViewNumber},
    drb::INITIAL_DRB_RESULT,
    epoch_membership::EpochMembershipCoordinator,
    message::{EXTERNAL_MESSAGE_VERSION, MessageKind},
    request_response::ProposalRequestPayload,
    simple_vote::QuorumData2,
    traits::signature_key::{SchemeId, SignatureKey},
    x25519::Keypair,
};
use tokio::time::timeout;

use super::common::{
    runner::{DropInbound, NetworkRunner, NodeAction, NodeChange},
    runner_types::{MembershipSetup, RunnerTypes},
    views,
};
use crate::{
    client::CoordinatorClient,
    helpers::test_upgrade_lock,
    message::{
        Certificate1, ConsensusMessage, Message, MessageType, ProposalFetchMessage,
        ProposalFetchRequest, Unchecked, Validated,
    },
    network::Cliquenet,
};

const NUM_NODES: usize = 5;
/// Above 5, because an epoch's root is 5 blocks before its boundary.
const EPOCH_HEIGHT: u64 = 10;
/// Epochs 1 and 2 are BLS; from epoch 3 on, stake tables name validators by
/// their SLH-DSA keys.
const SWITCH_EPOCH: EpochNumber = EpochNumber::new(3);
/// An epoch past the switch: its peer window, epochs 3 to 5, holds only
/// stake tables named by SLH-DSA keys.
const PAST_SWITCH_EPOCH: EpochNumber = EpochNumber::new(4);
/// The last epoch [`PastSwitch`] holds a stake table for.
const LAST_EPOCH: EpochNumber = EpochNumber::new(5);
/// The node past the switch.
const OBSERVER: usize = 0;
/// A member of every epoch, whose network runs as a node behind the switch.
const MEMBER: usize = 1;
/// A view in [`PAST_SWITCH_EPOCH`].
const VIEW: ViewNumber = ViewNumber::new(41);
/// How long a test waits for a message to arrive.
const ARRIVAL: Duration = Duration::from_secs(10);
/// Networks handshake only with networks of the same name.
const NETWORK_NAME: &str = "test-peer-map-bls-entry";

// The peer map.

/// After the switch, the peer map lists every other member under the BLS key
/// of its validator record, as well as under its SLH-DSA key. The BLS key has
/// no stake in that epoch.
#[tokio::test(flavor = "multi_thread")]
async fn peer_map_of_an_slh_dsa_epoch_lists_each_member_under_its_bls_key() {
    let past = PastSwitch::new().await;
    let peer_keys = past.network.sender().peer_keys();
    let stake_table = past
        .membership
        .stake_table_for_epoch(PAST_SWITCH_EPOCH)
        .expect("setup: the stake table of the epoch is registered");

    for (index, member) in past.members() {
        assert!(
            stake_table.has_stake(&member.slh_dsa_key),
            "setup: member {index} has stake under its SLH-DSA key in epoch {PAST_SWITCH_EPOCH}"
        );
        assert!(
            stake_table.stake(&member.bls_key).is_none(),
            "member {index}'s BLS key is in the stake table of epoch {PAST_SWITCH_EPOCH}"
        );
        assert!(
            !stake_table.has_stake(&member.bls_key),
            "member {index}'s BLS key has stake in epoch {PAST_SWITCH_EPOCH}"
        );
        assert!(
            peer_keys.contains(&member.slh_dsa_key),
            "setup: the peer map of epoch {PAST_SWITCH_EPOCH} lists member {index} under its \
             SLH-DSA key; peer keys: {peer_keys:?}"
        );
        assert!(
            peer_keys.contains(&member.bls_key),
            "the peer map of epoch {PAST_SWITCH_EPOCH} does not list member {index} under its BLS \
             key; peer keys: {peer_keys:?}"
        );
    }
}

// Messages from a node behind the switch.

/// A consensus message that names a member's BLS key, from that member's
/// transport source, is accepted after the switch. A node behind the switch
/// names its timeout votes so.
#[tokio::test(flavor = "multi_thread")]
async fn bls_named_consensus_message_from_a_members_source_is_accepted_after_the_switch() {
    let mut past = PastSwitch::new().await;
    let observer = &past.nodes[OBSERVER];
    let member = &past.nodes[MEMBER];
    let member_net = member.start_behind_the_switch(observer).await;
    let message = high_qc(member.bls_key, VIEW);

    member_net
        .sender()
        .unicast(VIEW, &observer.slh_dsa_key, &message)
        .expect("the network should take the message");
    let inbound = timeout(ARRIVAL, past.network.receive())
        .await
        .expect("no message arrived from the member")
        .unwrap_or_else(|err| {
            panic!(
                "the consensus message named by member {MEMBER}'s BLS key, from its source, is \
                 rejected: {err}"
            )
        });

    assert_eq!(inbound.message, message.into_unchecked());
    assert!(
        inbound.source_keys.contains(&member.bls_key),
        "source keys: {:?}",
        inbound.source_keys
    );
}

/// A request that names a member's BLS key, from that member's transport
/// source, carries that BLS key among its source keys, beside the member's
/// SLH-DSA key. Then a node past the switch serves a node behind it under the
/// key the request names. Both kinds of request count: a proposal fetch
/// request and an external message.
#[tokio::test(flavor = "multi_thread")]
async fn bls_named_request_carries_the_bls_key_among_its_source_keys() {
    let mut past = PastSwitch::new().await;
    let observer = &past.nodes[OBSERVER];
    let member = &past.nodes[MEMBER];
    let member_net = member.start_behind_the_switch(observer).await;

    for (kind, message) in [
        ("proposal fetch request", bls_proposal_fetch_request(member)),
        ("external message", external(member.bls_key, b"request")),
    ] {
        member_net
            .sender()
            .unicast(VIEW, &observer.slh_dsa_key, &message)
            .expect("the network should take the message");
        let inbound = timeout(ARRIVAL, past.network.receive())
            .await
            .unwrap_or_else(|_| panic!("the {kind} did not arrive"))
            .unwrap_or_else(|err| panic!("the {kind} is rejected: {err}"));

        assert_eq!(inbound.message.sender, member.bls_key, "{kind}");
        let source_keys: HashSet<_> = inbound.source_keys.iter().copied().collect();
        assert!(
            source_keys.contains(&member.slh_dsa_key),
            "setup: the {kind} carries member {MEMBER}'s SLH-DSA key; source keys: {source_keys:?}"
        );
        assert!(
            source_keys.contains(&member.bls_key),
            "the {kind} named by member {MEMBER}'s BLS key does not carry that key among its \
             source keys: {source_keys:?}"
        );
    }
}

// Messages to a node behind the switch.

/// A node past the switch reaches a member under the BLS key of its validator
/// record. So it can reply to a node behind the switch, for example with
/// catchup evidence for its timeout vote.
#[tokio::test(flavor = "multi_thread")]
async fn unicast_to_a_members_bls_key_reaches_it_after_the_switch() {
    let past = PastSwitch::new().await;
    let observer = &past.nodes[OBSERVER];
    let member = &past.nodes[MEMBER];
    let mut member_net = member.start_behind_the_switch(observer).await;
    let reply = high_qc(observer.slh_dsa_key, VIEW);
    // Sent after the reply, in the same slot, to a key the peer map holds.
    let marker = high_qc(observer.slh_dsa_key, VIEW + 1);

    let sender = past.network.sender();
    sender
        .unicast(VIEW, &member.bls_key, &reply)
        .expect("the network should take the reply");
    sender
        .unicast(VIEW, &member.slh_dsa_key, &marker)
        .expect("the network should take the marker");

    let received = received_until(&mut member_net, &marker.into_unchecked()).await;
    assert!(
        received.contains(&reply.into_unchecked()),
        "the message to member {MEMBER}'s BLS key did not arrive before the marker; received: \
         {received:#?}"
    );
}

// A network across the key switch.

/// A node that starts from genesis after the switch times out its first view
/// and sends a timeout vote named by its BLS key. A live peer accepts it, and
/// the late node then gets catchup evidence from a peer before the peers time
/// out view 44, the first view the late node leads.
#[tokio::test(flavor = "multi_thread")]
async fn late_nodes_bls_timeout_vote_is_answered_with_catchup_evidence_after_the_switch() {
    /// Leads views 4, 9, ..., 39 while offline, and next leads view 44.
    const LATE_NODE: usize = 4;
    /// Times out, so the node starts once view 40, block 32 in epoch 4, has
    /// decided.
    const START_VIEW: u64 = 39;
    /// The first view the late node leads after it starts.
    const FIRST_LED_VIEW: ViewNumber = ViewNumber::new(44);
    let late_keys = TestTypesDualKey::node_keys(LATE_NODE).all_keys;
    assert_eq!(late_keys[0].scheme(), SchemeId::Bls, "setup");
    let tap = Arc::new(Mutex::new(CatchupTap::default()));
    let mut runner = NetworkRunner::<TestTypesDualKey>::builder()
        .num_nodes(NUM_NODES)
        .epoch_height(EPOCH_HEIGHT)
        .key_switch_epoch(*SWITCH_EPOCH)
        .target_decisions(35)
        .max_runtime(Duration::from_secs(300))
        .expected_failed_views(views((4..=START_VIEW).step_by(NUM_NODES)))
        .node_changes(vec![(
            START_VIEW,
            vec![NodeChange {
                idx: LATE_NODE,
                action: NodeAction::Start,
            }],
        )])
        .drop_inbound(catchup_tap(
            Arc::clone(&tap),
            LATE_NODE,
            late_keys,
            ViewNumber::new(START_VIEW),
            FIRST_LED_VIEW,
        ))
        .build();
    let started = Instant::now();
    runner.run().await.unwrap();

    // Taken out of the lock, so a failed assertion leaves no poisoned lock for
    // the networks still running.
    let tap = std::mem::take(&mut *tap.lock().unwrap());
    tap.assert_vote_answered_before_timeout(started, FIRST_LED_VIEW);
}

// Helpers.

/// A node of the test network: its keys, and the x25519 keypair and address
/// its validator record holds.
struct Node {
    bls_key: ConsensusPubKey,
    slh_dsa_key: ConsensusPubKey,
    private_key: ConsensusPrivKey,
    keypair: Keypair,
    info: PeerConnectInfo,
}

impl Node {
    /// Node `index`, at an address of its own.
    fn new(index: usize) -> Self {
        let keys = TestTypesDualKey::node_keys(index);
        let [bls_key, slh_dsa_key] = <[ConsensusPubKey; 2]>::try_from(keys.all_keys)
            .expect("a dual-key node has a BLS and an SLH-DSA key");
        assert_eq!(bls_key, keys.genesis_key, "setup");
        assert_eq!(bls_key.scheme(), SchemeId::Bls, "setup");
        assert_eq!(slh_dsa_key.scheme(), SchemeId::SlhDsa, "setup");
        // The x25519 key the membership gives the node's validator record.
        let keypair = Keypair::derive_from::<ConsensusPubKey>(&keys.private_key)
            .expect("a test key derives an x25519 key");
        let info = PeerConnectInfo {
            x25519_key: keypair.public_key(),
            p2p_addr: NetAddr::Inet(
                Ipv4Addr::LOCALHOST.into(),
                test_utils::reserve_tcp_port().expect("a free port"),
            ),
        };
        Self {
            bls_key,
            slh_dsa_key,
            private_key: keys.private_key,
            keypair,
            info,
        }
    }

    /// Start this node's network as a node behind the switch has it: named by
    /// its BLS key, with `peer` among its peers under both of `peer`'s keys.
    async fn start_behind_the_switch(&self, peer: &Node) -> Cliquenet<TestTypesDualKey> {
        let peers = [peer.bls_key, peer.slh_dsa_key].map(|key| (key, peer.info.clone()));
        Cliquenet::create(
            NETWORK_NAME,
            self.bls_key,
            self.keypair.clone(),
            self.info.p2p_addr.clone(),
            peers,
            None,
            test_upgrade_lock(),
            Box::new(NoMetrics),
        )
        .await
        .expect("cliquenet creation should succeed")
    }
}

/// Node [`OBSERVER`] of a network that switches to SLH-DSA keys at
/// [`SWITCH_EPOCH`], whose network has applied every epoch up to
/// [`PAST_SWITCH_EPOCH`].
struct PastSwitch {
    /// Every node of the network, by index.
    nodes: Vec<Node>,
    /// The memberships the observer's network applied its epochs from: every
    /// node is a member of every epoch, at its own address.
    membership: EpochMembershipCoordinator<TestTypesDualKey>,
    network: Cliquenet<TestTypesDualKey>,
    /// Kept open for the leaf fetcher of the membership.
    _leaf_fetcher: (
        CoordinatorClient<TestTypesDualKey>,
        async_broadcast::Sender<ExternalMessage>,
    ),
}

impl PastSwitch {
    async fn new() -> Self {
        let nodes: Vec<_> = (0..NUM_NODES).map(Node::new).collect();
        let connect_infos: Vec<_> = nodes.iter().map(|node| node.info.clone()).collect();
        let setup = MembershipSetup {
            num_nodes: NUM_NODES,
            epoch_height: EPOCH_HEIGHT,
            schedule: None,
            connect_infos: &connect_infos,
            key_switch_epoch: Some(SWITCH_EPOCH),
        };
        let observer = &nodes[OBSERVER];
        let (membership, _storage, client, external_tx) =
            TestTypesDualKey::membership(&setup, observer.bls_key, TestStorage::default());
        for epoch in *SWITCH_EPOCH..=*LAST_EPOCH {
            membership
                .membership()
                .register_epoch(EpochNumber::new(epoch), INITIAL_DRB_RESULT);
        }
        let mut network = Cliquenet::create(
            NETWORK_NAME,
            observer.bls_key,
            observer.keypair.clone(),
            observer.info.p2p_addr.clone(),
            vec![],
            None,
            test_upgrade_lock(),
            Box::new(NoMetrics),
        )
        .await
        .expect("cliquenet creation should succeed");
        for epoch in *EpochNumber::genesis()..=*PAST_SWITCH_EPOCH {
            network
                .apply_epoch(EpochNumber::new(epoch), &membership)
                .expect("the network applies the epoch");
        }
        Self {
            nodes,
            membership,
            network,
            _leaf_fetcher: (client, external_tx),
        }
    }

    /// Every node but the observer, with its index.
    fn members(&self) -> impl Iterator<Item = (usize, &Node)> {
        self.nodes
            .iter()
            .enumerate()
            .filter(|(index, _)| *index != OBSERVER)
    }
}

/// A consensus message naming `named`: a certificate of `view` that only this
/// test makes.
fn high_qc(named: ConsensusPubKey, view: ViewNumber) -> Message<TestTypesDualKey, Validated> {
    let data = QuorumData2 {
        leaf_commit: Commitment::from_raw([*view as u8; 32]),
        epoch: Some(PAST_SWITCH_EPOCH),
        block_number: Some(*view),
    };
    let certificate = Certificate1::new(data, data.commit(), view, None, PhantomData);
    Message {
        sender: named,
        message_type: MessageType::Consensus(ConsensusMessage::HighQc(certificate)),
    }
}

/// A proposal fetch request for [`VIEW`] as a node behind the switch sends it:
/// named by `node`'s BLS key and signed with its BLS secret, in an envelope
/// that names the same key.
fn bls_proposal_fetch_request(node: &Node) -> Message<TestTypesDualKey, Validated> {
    let payload = ProposalRequestPayload {
        view_number: VIEW,
        key: node.bls_key,
    };
    let signature =
        ConsensusPubKey::sign(&node.private_key, payload.commit().as_ref(), SchemeId::Bls)
            .expect("the key signs");
    Message {
        sender: node.bls_key,
        message_type: MessageType::ProposalFetch(ProposalFetchMessage::Request(
            ProposalFetchRequest { payload, signature },
        )),
    }
}

/// An external message as a node frames it for the wire: a hotshot-types
/// message at the external message version, which names `named`. The network
/// sends the bytes of an external message as they are.
fn external(named: ConsensusPubKey, data: &[u8]) -> Message<TestTypesDualKey, Validated> {
    let framed = hotshot_types::message::Message::<TestTypesDualKey> {
        sender: named,
        kind: MessageKind::External(data.to_vec()),
    };
    let bytes = versions::encode(EXTERNAL_MESSAGE_VERSION, &framed)
        .expect("the external message should serialize");
    Message {
        sender: named,
        message_type: MessageType::External(bytes),
    }
}

/// The messages `network` receives before `marker`.
async fn received_until(
    network: &mut Cliquenet<TestTypesDualKey>,
    marker: &Message<TestTypesDualKey, Unchecked>,
) -> Vec<Message<TestTypesDualKey, Unchecked>> {
    let mut received = Vec::new();
    loop {
        let message = timeout(ARRIVAL, network.receive())
            .await
            .expect("the marker should arrive")
            .expect("the marker's sender is a known peer")
            .message;
        if message == *marker {
            return received;
        }
        received.push(message);
    }
}

/// What [`catchup_tap`] saw, and when.
#[derive(Default)]
struct CatchupTap {
    /// When a live peer accepted a timeout vote named by the late node's BLS
    /// key.
    bls_timeout_votes_accepted: Vec<Instant>,
    /// When the late node accepted catchup evidence from a peer for a view at
    /// or above its start view, and that view.
    evidence: Vec<(Instant, ViewNumber)>,
    /// When the late node accepted a timeout vote from a peer for the first
    /// view it leads.
    first_led_view_timeout_votes: Vec<Instant>,
}

impl CatchupTap {
    /// A live peer accepted the late node's BLS-named timeout vote, and the
    /// late node then got catchup evidence before the peers timed out
    /// `first_led_view`, if they did. Times are reported from `started`.
    fn assert_vote_answered_before_timeout(&self, started: Instant, first_led_view: ViewNumber) {
        let since_start = |at: &Instant| at.duration_since(started);
        let Some(accepted) = self.bls_timeout_votes_accepted.iter().min() else {
            panic!("no live peer accepted a timeout vote named by the late node's BLS key");
        };
        let Some((evidence_at, evidence_view)) = self
            .evidence
            .iter()
            .filter(|(at, _)| at >= accepted)
            .min_by_key(|(at, _)| *at)
        else {
            panic!(
                "the late node got no catchup evidence after a peer accepted its BLS timeout vote \
                 at {:?}; evidence (time, view): {:?}",
                since_start(accepted),
                self.evidence
                    .iter()
                    .map(|(at, view)| (since_start(at), *view))
                    .collect::<Vec<_>>()
            );
        };
        if let Some(timed_out) = self.first_led_view_timeout_votes.iter().min() {
            assert!(
                evidence_at < timed_out,
                "the late node got catchup evidence for view {evidence_view} at {:?}, not before \
                 the peers timed out view {first_led_view} at {:?}",
                since_start(evidence_at),
                since_start(timed_out)
            );
        }
    }
}

/// A drop predicate that drops nothing, and notes in `tap` when the other
/// nodes accept a timeout vote named by `late_node`'s BLS key, and when the
/// late node accepts catchup evidence or a timeout vote for `first_led_view`
/// from another node.
///
/// `late_keys` are the late node's keys, its BLS key first.
fn catchup_tap(
    tap: Arc<Mutex<CatchupTap>>,
    late_node: usize,
    late_keys: Vec<ConsensusPubKey>,
    start_view: ViewNumber,
    first_led_view: ViewNumber,
) -> DropInbound<TestTypesDualKey> {
    let late_bls_key = late_keys[0];
    Arc::new(move |node, message| {
        let MessageType::Consensus(consensus) = &message.message_type else {
            return false;
        };
        let now = Instant::now();
        let mut tap = tap.lock().unwrap();
        if node != late_node {
            if message.sender == late_bls_key && timeout_vote_view(consensus).is_some() {
                tap.bls_timeout_votes_accepted.push(now);
            }
        } else if !late_keys.contains(&message.sender) {
            if let Some(view) = evidence_view(consensus).filter(|view| *view >= start_view) {
                tap.evidence.push((now, view));
            }
            if timeout_vote_view(consensus) == Some(first_led_view) {
                tap.first_led_view_timeout_votes.push(now);
            }
        }
        false
    })
}

/// The view of a timeout vote of either version.
fn timeout_vote_view(
    message: &ConsensusMessage<TestTypesDualKey, Unchecked>,
) -> Option<ViewNumber> {
    match message {
        ConsensusMessage::TimeoutVote(vote) => Some(vote.vote.view_number),
        ConsensusMessage::TimeoutVote3(vote) => Some(vote.view),
        _ => None,
    }
}

/// The view of a message that a node sends as catchup evidence.
fn evidence_view(message: &ConsensusMessage<TestTypesDualKey, Unchecked>) -> Option<ViewNumber> {
    match message {
        ConsensusMessage::HighQc(certificate) => Some(certificate.view_number),
        ConsensusMessage::TimeoutCertificate(certificate) => Some(certificate.view_number),
        ConsensusMessage::TimeoutCertificate3(certificate) => Some(certificate.view_number),
        _ => None,
    }
}
