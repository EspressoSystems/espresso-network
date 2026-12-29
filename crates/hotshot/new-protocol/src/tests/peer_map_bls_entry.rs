//! A node past the key switch keeps each member's BLS key in its peer map.
//!
//! From the first SLH-DSA epoch, stake tables name validators by their SLH-DSA
//! keys, so the peer window of an epoch past the switch holds no BLS key. A
//! node that is still in a BLS epoch (it started from genesis, or it is back
//! from an outage) names its messages by its BLS key. So a node past the switch
//! also lists each member under the BLS key of its validator record, on the
//! x25519 key and address of the member's SLH-DSA key. Then it accepts the
//! timeout votes and the requests of a node behind the switch, and it can reply
//! to them.
//!
//! That BLS key is no consensus key. A node past the switch rejects every other
//! consensus message and every block message named by it, and a timeout vote
//! signed by it carries no stake.

use std::{
    any::type_name,
    collections::HashSet,
    marker::PhantomData,
    net::Ipv4Addr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use alloy::primitives::U256;
use committable::{Commitment, Committable};
use hotshot_example_types::{
    block_types::{TestBlockHeader, TestMetadata, TestTransaction},
    membership::fetcher::ExternalMessage,
    node_types::TestTypesDualKey,
    storage_types::TestStorage,
};
use hotshot_metrics::NoMetrics;
use hotshot_types::{
    PeerConfig, PeerConnectInfo,
    addr::NetAddr,
    consensus_pub_key::ConsensusPubKey,
    consensus_signature::{ConsensusPrivKey, ConsensusSignature},
    data::{
        EpochNumber, UpgradeProposal2, VidCommitment, VidDisperseShare2, ViewNumber,
        vid_disperse::AvidmGf2DisperseShareFragment,
    },
    drb::INITIAL_DRB_RESULT,
    epoch_membership::EpochMembershipCoordinator,
    message::{EXTERNAL_MESSAGE_VERSION, MessageKind, Proposal as SignedProposal, UpgradeLock},
    request_response::ProposalRequestPayload,
    signature_key::BLSPubKey,
    signer::Signer,
    simple_certificate::{
        OneHonestThreshold, SuccessThreshold, Threshold, TimeoutCertificate2, TimeoutCertificate3,
    },
    simple_vote::{
        QuorumData2, SimpleVote, TimeoutData2, TimeoutData3, TimeoutVote2, UpgradeProposalData2,
        VersionedVoteData, Vote2Data, Voteable,
    },
    traits::{
        election::Membership,
        signature_key::{SchemeId, SignatureKey},
    },
    utils::BuilderCommitment,
    x25519::Keypair,
};
use tokio::time::timeout;
use vbs::version::Version;

use super::common::{
    runner::{DropInbound, NetworkRunner, NodeAction, NodeChange},
    runner_types::{MembershipSetup, RunnerTypes},
    utils::{TestData, vid_fragments},
    views,
};
use crate::{
    client::CoordinatorClient,
    helpers::{test_timeout_epoch_lock, test_upgrade_lock},
    message::{
        BlockMessage, Certificate1, Certificate2, ConsensusMessage, DedupManifest,
        EpochChangeMessage, Message, MessageType, Proposal, ProposalFetchMessage,
        ProposalFetchRequest, ProposalMessage, ReVote, ReVoteMessage, TimeoutBallot,
        TimeoutVoteMessage, TimeoutVoteMessage3, TransactionMessage, Unchecked, Validated, Vote1,
        fetch::{Request, Response},
        payload::{PayloadFetchMessage, PayloadRequestBody, PayloadResponseBody},
    },
    network::{Cliquenet, Inbound, NetworkError},
    vote::{Ballot, SimpleTally, Tally, TimeoutTally, VoteCollector},
};

const NUM_NODES: usize = 5;
/// Above 5, because an epoch's root is 5 blocks before its boundary.
const EPOCH_HEIGHT: u64 = 10;
/// The last epoch whose stake table names validators by their BLS keys.
const LAST_BLS_EPOCH: EpochNumber = EpochNumber::new(2);
/// Epochs 1 and 2 are BLS; from epoch 3 on, stake tables name validators by
/// their SLH-DSA keys.
const SWITCH_EPOCH: EpochNumber = EpochNumber::new(3);
/// An epoch past the switch: its peer window, epochs 3 to 5, holds only
/// stake tables named by SLH-DSA keys.
const PAST_SWITCH_EPOCH: EpochNumber = EpochNumber::new(4);
/// In a membership with a leaver, the first epoch whose committees leave it
/// out.
const LEAVE_EPOCH: EpochNumber = EpochNumber::new(5);
/// The last epoch [`memberships`] holds a stake table for: the window of the
/// epoch after [`LEAVE_EPOCH`] ends there.
const LAST_EPOCH: EpochNumber = EpochNumber::new(7);
/// The node past the switch.
const OBSERVER: usize = 0;
/// A member of every epoch, whose network runs as a node behind the switch.
const MEMBER: usize = 1;
/// Another member of every epoch.
const OTHER_MEMBER: usize = 2;
/// A view in [`PAST_SWITCH_EPOCH`].
const VIEW: ViewNumber = ViewNumber::new(41);
/// The view of a member's first marker, above the view of every other
/// message a test sends.
const MARKER_VIEW: ViewNumber = ViewNumber::new(1000);
/// How long a test waits for a message to arrive.
const ARRIVAL: Duration = Duration::from_secs(10);
/// How long a test waits for a message that must not arrive.
const STRAY: Duration = Duration::from_millis(250);
/// How long a test waits to see that votes form no certificate.
const NO_CERTIFICATE: Duration = Duration::from_millis(500);
/// How long a test waits for votes to form a certificate.
const CERTIFICATE: Duration = Duration::from_secs(10);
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

/// A member that leaves after the switch leaves the peer map under both its
/// keys once no stake table of the window names it. Its x25519 party goes with
/// them, so nothing it sends arrives any more.
#[tokio::test(flavor = "multi_thread")]
async fn member_that_leaves_after_the_switch_leaves_the_peer_map_under_both_keys() {
    let mut past = PastSwitch::with_leaver(MEMBER, LEAVE_EPOCH).await;
    let member_keys = past.nodes[MEMBER].keys();
    let observer_key = past.nodes[OBSERVER].slh_dsa_key;
    let mut member_net = MemberNet::start(&past.nodes[MEMBER], &past.nodes[OBSERVER]).await;
    let mut other_net = MemberNet::start(&past.nodes[OTHER_MEMBER], &past.nodes[OBSERVER]).await;
    let before_leaving = high_qc(past.nodes[MEMBER].slh_dsa_key, VIEW);
    let delivery = past.deliver(&mut member_net, &before_leaving).await;
    assert!(
        matches!(delivery, Delivery::Accepted(_)),
        "setup: the observer receives from member {MEMBER} before it leaves: {}",
        delivery.describe()
    );

    past.apply_epoch(LEAVE_EPOCH);
    let peer_keys = past.network.sender().peer_keys();
    assert!(
        member_keys.iter().all(|key| peer_keys.contains(key)),
        "setup: epoch {} names member {MEMBER}, so the peer map of epoch {LEAVE_EPOCH} keeps both \
         its keys; peer keys: {peer_keys:?}",
        LEAVE_EPOCH - 1
    );
    let left = LEAVE_EPOCH + 1;
    past.apply_epoch(left);
    let peer_keys = past.network.sender().peer_keys();
    for key in member_keys {
        assert!(
            !peer_keys.contains(&key),
            "no stake table of the window of epoch {left} names member {MEMBER}, but its peer map \
             still lists the member under its {:?} key; peer keys: {peer_keys:?}",
            key.scheme()
        );
    }

    member_net.send(
        &observer_key,
        &high_qc(past.nodes[MEMBER].slh_dsa_key, VIEW + 1),
    );
    let marker = other_net.send_marker(&observer_key);
    let before_marker = past.results_until(&marker).await;
    assert!(
        before_marker.is_empty(),
        "the observer still receives from member {MEMBER}'s x25519 party after it left: \
         {before_marker:?}"
    );
    let stray = timeout(STRAY, past.network.receive()).await;
    assert!(
        stray.is_err(),
        "the observer still receives from member {MEMBER}'s x25519 party after it left: {stray:?}"
    );
}

// The windows that cross the switch.

/// In the windows of epochs 2 and 3, a member's BLS key is its key in the
/// stake table of epoch 2, so it is a full peer, as before the switch. The
/// observer accepts a message of every kind named by it from the member's
/// source.
#[tokio::test(flavor = "multi_thread")]
async fn bls_key_is_a_full_peer_in_the_windows_across_the_switch() {
    for epoch in [LAST_BLS_EPOCH, SWITCH_EPOCH] {
        let mut past = PastSwitch::at(epoch).await;
        let bls_key = past.nodes[MEMBER].bls_key;
        let stake_table = past
            .membership
            .stake_table_for_epoch(LAST_BLS_EPOCH)
            .expect("setup: the stake table of the epoch is registered");
        assert!(
            stake_table.has_stake(&bls_key),
            "setup: member {MEMBER} has stake under its BLS key in epoch {LAST_BLS_EPOCH}"
        );
        let peer_keys = past.network.sender().peer_keys();
        assert!(
            peer_keys.contains(&bls_key),
            "the peer map of epoch {epoch} does not list member {MEMBER} under its BLS key; peer \
             keys: {peer_keys:?}"
        );
        let kinds = Kinds::new(&past.nodes[MEMBER], &past.membership).await;
        let mut member_net = MemberNet::start(&past.nodes[MEMBER], &past.nodes[OBSERVER]).await;

        let deliveries = past
            .bls_named_deliveries(&mut member_net, |named| kinds.all(named))
            .await;
        let not_accepted = not_accepted(&deliveries);
        assert!(
            not_accepted.is_empty(),
            "in the window of epoch {epoch}, the observer does not accept these messages named by \
             member {MEMBER}'s BLS key from its source: {not_accepted:#?}"
        );
    }
}

// Messages from a node behind the switch.

/// After the switch, a member's BLS key is no consensus key. The observer
/// rejects every consensus message but a timeout vote named by it, even from
/// the member's own source.
#[tokio::test(flavor = "multi_thread")]
async fn bls_named_consensus_messages_but_timeout_votes_are_rejected_after_the_switch() {
    let mut past = PastSwitch::new().await;
    let kinds = Kinds::new(&past.nodes[MEMBER], &past.membership).await;
    let mut member_net = MemberNet::start(&past.nodes[MEMBER], &past.nodes[OBSERVER]).await;

    let deliveries = past
        .bls_named_deliveries(&mut member_net, |named| kinds.consensus(named))
        .await;
    let not_rejected = not_rejected(&deliveries);
    assert!(
        not_rejected.is_empty(),
        "after the switch, the observer does not reject these consensus messages named by member \
         {MEMBER}'s BLS key from its source: {not_rejected:#?}"
    );
}

/// After the switch, the observer rejects a block message named by a
/// member's BLS key, even from the member's own source.
#[tokio::test(flavor = "multi_thread")]
async fn bls_named_block_messages_are_rejected_after_the_switch() {
    let mut past = PastSwitch::new().await;
    let kinds = Kinds::new(&past.nodes[MEMBER], &past.membership).await;
    let mut member_net = MemberNet::start(&past.nodes[MEMBER], &past.nodes[OBSERVER]).await;

    let deliveries = past
        .bls_named_deliveries(&mut member_net, |named| kinds.block(named))
        .await;
    let not_rejected = not_rejected(&deliveries);
    assert!(
        not_rejected.is_empty(),
        "after the switch, the observer does not reject these block messages named by member \
         {MEMBER}'s BLS key from its source: {not_rejected:#?}"
    );
}

/// After the switch, the observer accepts a timeout vote named by a member's
/// BLS key from its source, so a node behind the switch gets catchup evidence
/// for it. Payload and proposal fetch messages so named are accepted too, and
/// each carries the BLS key among its source keys.
#[tokio::test(flavor = "multi_thread")]
async fn bls_named_timeout_votes_and_fetch_messages_are_accepted_after_the_switch() {
    let mut past = PastSwitch::new().await;
    let bls_key = past.nodes[MEMBER].bls_key;
    let kinds = Kinds::new(&past.nodes[MEMBER], &past.membership).await;
    let mut member_net = MemberNet::start(&past.nodes[MEMBER], &past.nodes[OBSERVER]).await;

    let deliveries = past
        .bls_named_deliveries(&mut member_net, |named| {
            [kinds.timeout_votes(named), kinds.fetches(named)].concat()
        })
        .await;
    let not_accepted = not_accepted(&deliveries);
    assert!(
        not_accepted.is_empty(),
        "after the switch, the observer does not accept these messages named by member {MEMBER}'s \
         BLS key from its source: {not_accepted:#?}"
    );
    for (kind, delivery) in &deliveries {
        if let Delivery::Accepted(inbound) = delivery {
            assert!(
                inbound.source_keys.contains(&bls_key),
                "the {kind} named by member {MEMBER}'s BLS key does not carry that key among its \
                 source keys: {:?}",
                inbound.source_keys
            );
        }
    }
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

// Timeout votes signed by BLS keys.

/// In an SLH-DSA epoch, timeout votes signed by the validators' BLS keys add
/// no weight to a timeout certificate, of either threshold. The same votes
/// signed by their SLH-DSA keys form one.
#[tokio::test(flavor = "multi_thread")]
async fn bls_signed_timeout_votes_add_no_weight_in_an_slh_dsa_epoch() {
    let lock = test_timeout_epoch_lock();
    let ballot = |node: &Node, scheme| timeout_ballot(node, scheme, &lock);
    assert_bls_signed_votes_add_no_weight::<
        TimeoutTally<TestTypesDualKey, SuccessThreshold>,
        SuccessThreshold,
    >(lock.clone(), ballot)
    .await;
    assert_bls_signed_votes_add_no_weight::<
        TimeoutTally<TestTypesDualKey, OneHonestThreshold>,
        OneHonestThreshold,
    >(lock.clone(), ballot)
    .await;
}

/// The same for timeout votes of the form without a lock: in an SLH-DSA
/// epoch, those signed by the validators' BLS keys add no weight, and those
/// signed by their SLH-DSA keys form a certificate.
#[tokio::test(flavor = "multi_thread")]
async fn bls_signed_lockless_timeout_votes_add_no_weight_in_an_slh_dsa_epoch() {
    let lock = test_upgrade_lock();
    let vote = |node: &Node, scheme| timeout2_vote(node, scheme, &lock);
    assert_bls_signed_votes_add_no_weight::<
        SimpleTally<TestTypesDualKey, TimeoutVote2<TestTypesDualKey>, SuccessThreshold>,
        SuccessThreshold,
    >(lock.clone(), vote)
    .await;
    assert_bls_signed_votes_add_no_weight::<
        SimpleTally<TestTypesDualKey, TimeoutVote2<TestTypesDualKey>, OneHonestThreshold>,
        OneHonestThreshold,
    >(lock.clone(), vote)
    .await;
}

// A network across the key switch.

/// A node that starts from genesis after the switch times out its first view
/// and sends a timeout vote named by its BLS key. A live peer accepts it, and
/// the late node then gets catchup evidence from a peer before the peers time
/// out view 44, the first view the late node leads.
///
/// This checks the peers' side: they hear the vote and reply to the BLS key.
/// The runner gives every node all keys of every peer, so the late node also
/// accepts the reply, which the peer names by its SLH-DSA key. A real node
/// accepts it only once its peer window reaches the switch epoch (tracker F94).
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

// A DA committee that still names its members by their BLS keys.

/// A node's configuration names the DA committee by BLS keys, also after the
/// switch, and its copy of a member may have no connect info. The peer map
/// still lists the member under its BLS key, with the connect info of its
/// validator record, so a message to that key reaches the member.
#[tokio::test(flavor = "multi_thread")]
async fn da_copy_without_connect_info_keeps_the_members_bls_key_in_the_peer_map() {
    let past = PastSwitch::with_bls_named_da(DaCopy::Missing).await;
    let bls_key = past.nodes[MEMBER].bls_key;
    let peer_keys = past.network.sender().peer_keys();
    assert!(
        peer_keys.contains(&bls_key),
        "the DA committee of epoch {PAST_SWITCH_EPOCH} names member {MEMBER} by its BLS key \
         without connect info, and the peer map does not list the member under that key; peer \
         keys: {peer_keys:?}"
    );
    assert_unicast_to_bls_key_reaches_member(&past, DaCopy::Missing).await;
}

/// A stale DA copy of a member, with another x25519 key at an address where
/// nothing listens, does not replace the connect info of the member's
/// validator record. A message to the member's BLS key still reaches it.
#[tokio::test(flavor = "multi_thread")]
async fn stale_da_copy_does_not_replace_the_connect_info_of_the_members_bls_key() {
    let past = PastSwitch::with_bls_named_da(DaCopy::Stale).await;
    assert_unicast_to_bls_key_reaches_member(&past, DaCopy::Stale).await;
}

/// The BLS key that the DA committee names a member by is still no consensus
/// key, whatever connect info the DA copy holds. From the member's source, the
/// observer rejects every consensus message but a timeout vote named by it, and
/// accepts a timeout vote named by it.
#[tokio::test(flavor = "multi_thread")]
async fn bls_key_in_the_da_committee_is_still_no_consensus_key_after_the_switch() {
    for copy in [DaCopy::Current, DaCopy::Missing, DaCopy::Stale] {
        let mut past = PastSwitch::with_bls_named_da(copy).await;
        let kinds = Kinds::new(&past.nodes[MEMBER], &past.membership).await;
        let mut member_net = MemberNet::start(&past.nodes[MEMBER], &past.nodes[OBSERVER]).await;

        let consensus = past
            .bls_named_deliveries(&mut member_net, |named| kinds.consensus(named))
            .await;
        let not_rejected = not_rejected(&consensus);
        assert!(
            not_rejected.is_empty(),
            "with a DA copy {}, the observer does not reject these consensus messages named by \
             member {MEMBER}'s BLS key from its source: {not_rejected:#?}",
            copy.describe()
        );
        let timeout_votes = past
            .bls_named_deliveries(&mut member_net, |named| kinds.timeout_votes(named))
            .await;
        let not_accepted = not_accepted(&timeout_votes);
        assert!(
            not_accepted.is_empty(),
            "with a DA copy {}, the observer does not accept these timeout votes named by member \
             {MEMBER}'s BLS key from its source: {not_accepted:#?}",
            copy.describe()
        );
    }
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

    /// Both its keys, the BLS key first.
    fn keys(&self) -> [ConsensusPubKey; 2] {
        [self.bls_key, self.slh_dsa_key]
    }

    /// Its key of `scheme`.
    fn key(&self, scheme: SchemeId) -> ConsensusPubKey {
        match scheme {
            SchemeId::Bls => self.bls_key,
            SchemeId::SlhDsa => self.slh_dsa_key,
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

/// A member's network, which runs as a node behind the switch runs it, and the
/// markers it has sent.
struct MemberNet {
    network: Cliquenet<TestTypesDualKey>,
    bls_key: ConsensusPubKey,
    /// Names the member's markers.
    slh_dsa_key: ConsensusPubKey,
    markers: u64,
}

impl MemberNet {
    /// Start `member`'s network behind the switch, with `observer` among its
    /// peers.
    async fn start(member: &Node, observer: &Node) -> Self {
        Self {
            network: member.start_behind_the_switch(observer).await,
            bls_key: member.bls_key,
            slh_dsa_key: member.slh_dsa_key,
            markers: 0,
        }
    }

    /// Send `message` to `to`, in the slot of [`VIEW`].
    fn send(&self, to: &ConsensusPubKey, message: &Message<TestTypesDualKey, Validated>) {
        self.network
            .sender()
            .unicast(VIEW, to, message)
            .expect("the network should take the message");
    }

    /// Send `to` a marker, which arrives after every message sent before it.
    ///
    /// It is a message no other one equals, named by the member's SLH-DSA
    /// key, which a node on either side of the switch accepts from the member.
    fn send_marker(&mut self, to: &ConsensusPubKey) -> Message<TestTypesDualKey, Unchecked> {
        let marker = high_qc(self.slh_dsa_key, MARKER_VIEW + self.markers);
        self.markers += 1;
        self.send(to, &marker);
        marker.into_unchecked()
    }
}

/// Node [`OBSERVER`] of a network that switches to SLH-DSA keys at
/// [`SWITCH_EPOCH`], whose network has applied every epoch up to a given one.
struct PastSwitch {
    /// Every node of the network, by index.
    nodes: Vec<Node>,
    /// The memberships the observer's network applies its epochs from.
    membership: EpochMembershipCoordinator<TestTypesDualKey>,
    network: Cliquenet<TestTypesDualKey>,
    /// Kept open for the leaf fetcher of the membership.
    _leaf_fetcher: LeafFetcher,
}

impl PastSwitch {
    /// The observer at [`PAST_SWITCH_EPOCH`], in a network whose nodes are
    /// members of every epoch.
    async fn new() -> Self {
        Self::at(PAST_SWITCH_EPOCH).await
    }

    /// The observer at `epoch`, in a network whose nodes are members of every
    /// epoch.
    async fn at(epoch: EpochNumber) -> Self {
        Self::start(epoch, None).await
    }

    /// The observer at [`PAST_SWITCH_EPOCH`], in a network where node `leaver`
    /// is in no committee from `leave_epoch` on.
    async fn with_leaver(leaver: usize, leave_epoch: EpochNumber) -> Self {
        Self::start(PAST_SWITCH_EPOCH, Some((leaver, leave_epoch))).await
    }

    async fn start(epoch: EpochNumber, leaver: Option<(usize, EpochNumber)>) -> Self {
        let nodes: Vec<_> = (0..NUM_NODES).map(Node::new).collect();
        let (membership, leaf_fetcher) = memberships(&nodes, leaver);
        let observer = &nodes[OBSERVER];
        let network = Cliquenet::create(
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
        let mut past = Self {
            nodes,
            membership,
            network,
            _leaf_fetcher: leaf_fetcher,
        };
        for epoch in *EpochNumber::genesis()..=*epoch {
            past.apply_epoch(EpochNumber::new(epoch));
        }
        past
    }

    fn apply_epoch(&mut self, epoch: EpochNumber) {
        self.network
            .apply_epoch(epoch, &self.membership)
            .expect("the network applies the epoch");
    }

    /// Every node but the observer, with its index.
    fn members(&self) -> impl Iterator<Item = (usize, &Node)> {
        self.nodes
            .iter()
            .enumerate()
            .filter(|(index, _)| *index != OBSERVER)
    }

    /// How the observer takes each message `messages` builds named by
    /// `member`'s BLS key, sent from the member's source, by kind.
    ///
    /// The message of each kind named by the member's SLH-DSA key goes first
    /// and must be accepted: so the message is well formed, and its source is
    /// the member's.
    async fn bls_named_deliveries(
        &mut self,
        member: &mut MemberNet,
        messages: impl Fn(ConsensusPubKey) -> Vec<(&'static str, Message<TestTypesDualKey, Validated>)>,
    ) -> Vec<(&'static str, Delivery)> {
        let by_slh_dsa_key = messages(member.slh_dsa_key);
        let by_bls_key = messages(member.bls_key);
        let mut deliveries = Vec::new();
        for ((kind, control), (_, message)) in by_slh_dsa_key.iter().zip(&by_bls_key) {
            let delivery = self.deliver(member, control).await;
            assert!(
                matches!(delivery, Delivery::Accepted(_)),
                "setup: the {kind} named by member's SLH-DSA key, from its source, is accepted: {}",
                delivery.describe()
            );
            deliveries.push((*kind, self.deliver(member, message).await));
        }
        deliveries
    }

    /// How the observer takes `message`, sent from `member`'s source.
    ///
    /// A marker follows the message, so one that `receive` neither accepts nor
    /// rejects shows as lost.
    async fn deliver(
        &mut self,
        member: &mut MemberNet,
        message: &Message<TestTypesDualKey, Validated>,
    ) -> Delivery {
        let observer = self.nodes[OBSERVER].slh_dsa_key;
        member.send(&observer, message);
        let marker = member.send_marker(&observer);
        let sent = message.clone().into_unchecked();
        let mut delivery = Delivery::Lost;
        for result in self.results_until(&marker).await {
            match result {
                Ok(inbound) if inbound.message == sent => {
                    delivery = Delivery::Accepted(Box::new(inbound))
                },
                // Delivery is at least once: an earlier message may arrive again.
                Ok(_) => {},
                Err(err) if !matches!(delivery, Delivery::Accepted(_)) => {
                    delivery = Delivery::Rejected(err)
                },
                Err(_) => {},
            }
        }
        delivery
    }

    /// Every result of the observer's `receive` before `marker`.
    async fn results_until(
        &mut self,
        marker: &Message<TestTypesDualKey, Unchecked>,
    ) -> Vec<Result<Inbound<TestTypesDualKey>, NetworkError>> {
        let mut results = Vec::new();
        loop {
            let result = timeout(ARRIVAL, self.network.receive())
                .await
                .expect("the marker should arrive");
            if matches!(&result, Ok(inbound) if inbound.message == *marker) {
                return results;
            }
            results.push(result);
        }
    }
}

/// How the observer's network took a message.
enum Delivery {
    /// `receive` gave it.
    Accepted(Box<Inbound<TestTypesDualKey>>),
    /// `receive` gave an error for it.
    Rejected(NetworkError),
    /// `receive` gave neither.
    Lost,
}

impl Delivery {
    /// The delivery in a few words, for a failure message.
    fn describe(&self) -> String {
        match self {
            Self::Accepted(inbound) => {
                format!("accepted, with source keys {:?}", inbound.source_keys)
            },
            Self::Rejected(err) if err.is_critical() => format!("rejected, critically: {err}"),
            Self::Rejected(err) => format!("rejected: {err}"),
            Self::Lost => "neither accepted nor rejected".to_string(),
        }
    }
}

/// The kinds among `deliveries` that `receive` did not reject with a
/// non-critical error, and how it took them.
fn not_rejected(deliveries: &[(&'static str, Delivery)]) -> Vec<(&'static str, String)> {
    deliveries
        .iter()
        .filter(|(_, delivery)| !matches!(delivery, Delivery::Rejected(err) if !err.is_critical()))
        .map(|(kind, delivery)| (*kind, delivery.describe()))
        .collect()
}

/// The kinds among `deliveries` that `receive` did not accept, and how it
/// took them.
fn not_accepted(deliveries: &[(&'static str, Delivery)]) -> Vec<(&'static str, String)> {
    deliveries
        .iter()
        .filter(|(_, delivery)| !matches!(delivery, Delivery::Accepted(_)))
        .map(|(kind, delivery)| (*kind, delivery.describe()))
        .collect()
}

/// What the membership's leaf fetcher needs kept open.
type LeafFetcher = (
    CoordinatorClient<TestTypesDualKey>,
    async_broadcast::Sender<ExternalMessage>,
);

/// The memberships the observer holds, of a network of `nodes` that switches
/// to SLH-DSA keys at [`SWITCH_EPOCH`], with a stake table for every epoch up
/// to [`LAST_EPOCH`].
///
/// Every node is a member of every epoch, at its own address, except
/// `leaver`, if given: that node is in no committee from its epoch on.
fn memberships(
    nodes: &[Node],
    leaver: Option<(usize, EpochNumber)>,
) -> (EpochMembershipCoordinator<TestTypesDualKey>, LeafFetcher) {
    let connect_infos: Vec<_> = nodes.iter().map(|node| node.info.clone()).collect();
    let setup = MembershipSetup {
        num_nodes: NUM_NODES,
        epoch_height: EPOCH_HEIGHT,
        schedule: None,
        connect_infos: &connect_infos,
        key_switch_epoch: Some(SWITCH_EPOCH),
    };
    let (membership, _storage, client, external_tx) =
        TestTypesDualKey::membership(&setup, nodes[OBSERVER].bls_key, TestStorage::default());
    // Epochs 0 and 1 hold stake tables from the start.
    for epoch in *LAST_BLS_EPOCH..=*LAST_EPOCH {
        membership
            .membership()
            .register_epoch(EpochNumber::new(epoch), INITIAL_DRB_RESULT);
    }
    if let Some((leaver, leave_epoch)) = leaver {
        leave(&membership, nodes[leaver].slh_dsa_key, leave_epoch);
    }
    (membership, (client, external_tx))
}

/// Leave the member named by `key` out of every committee from `epoch` on.
fn leave(
    memberships: &EpochMembershipCoordinator<TestTypesDualKey>,
    key: ConsensusPubKey,
    epoch: EpochNumber,
) {
    let before = memberships
        .stake_table_for_epoch(epoch - 1)
        .expect("setup: the stake table of the epoch before is registered");
    let quorum: Vec<_> = before
        .stake_table()
        .filter(|peer| peer.stake_table_entry.stake_key != key)
        .cloned()
        .collect();
    let da: Vec<_> = before
        .da_stake_table()
        .filter(|peer| peer.stake_table_entry.stake_key != key)
        .cloned()
        .collect();
    assert_eq!(
        quorum.len(),
        NUM_NODES - 1,
        "setup: the leaver was a member"
    );
    memberships.membership().add_quorum_committee(epoch, quorum);
    memberships.membership().add_da_committee(epoch, da);
}

/// What a member builds a message of each kind from, before it names the
/// message by one of its keys.
///
/// The transport checks no signature, so one signature of the member's serves
/// every message.
struct Kinds {
    signature: ConsensusSignature,
    revote: ReVoteMessage<TestTypesDualKey, Validated>,
    timeout_certificate3: TimeoutCertificate3<TestTypesDualKey>,
    vid_share: VidDisperseShare2<TestTypesDualKey>,
    vid_fragment: AvidmGf2DisperseShareFragment<TestTypesDualKey>,
}

impl Kinds {
    async fn new(
        member: &Node,
        memberships: &EpochMembershipCoordinator<TestTypesDualKey>,
    ) -> Self {
        let signature =
            ConsensusPubKey::sign(&member.private_key, b"peer map BLS entry", SchemeId::Bls)
                .expect("the key signs");
        let revote = ReVote {
            view: VIEW,
            epoch: PAST_SWITCH_EPOCH,
            cert1: certificate1(VIEW - 1),
            timeout: None,
        };
        let signer = Signer::new(member.private_key.clone(), memberships.clone());
        let revote = ReVoteMessage::new(revote, &signer).expect("the key signs");
        let timeout_certificate3 = TimeoutCertificate3::assemble(
            VIEW,
            PAST_SWITCH_EPOCH,
            &[member.bls_key.stake_table_entry(U256::from(1))],
            [(None, member.bls_key, signature.clone())],
            None,
        )
        .expect("one vote assembles");
        let (vid_share, vid_fragment) = vid_share_and_fragment(member.bls_key).await;
        Self {
            signature,
            revote,
            timeout_certificate3,
            vid_share,
            vid_fragment,
        }
    }

    /// A message of every kind but the external messages and the proposal
    /// fetch requests, named by `named`.
    fn all(
        &self,
        named: ConsensusPubKey,
    ) -> Vec<(&'static str, Message<TestTypesDualKey, Validated>)> {
        [
            self.consensus(named),
            self.timeout_votes(named),
            self.block(named),
            self.fetches(named),
        ]
        .concat()
    }

    /// A consensus message of every kind but the timeout votes, named by
    /// `named`.
    fn consensus(
        &self,
        named: ConsensusPubKey,
    ) -> Vec<(&'static str, Message<TestTypesDualKey, Validated>)> {
        let signed_proposal = SignedProposal::new(proposal(VIEW), self.signature.clone());
        let upgrade_proposal = UpgradeProposal2 {
            upgrade_proposal: upgrade_data(),
            view_number: VIEW,
        };
        let mut vid_fragment = self.vid_fragment.clone();
        vid_fragment.recipient_key = named;
        let mut vid_share = self.vid_share.clone();
        vid_share.recipient_key = named;
        let messages = [
            (
                "Proposal",
                ConsensusMessage::Proposal(ProposalMessage::validated(signed_proposal)),
            ),
            (
                "Vote1",
                ConsensusMessage::Vote1(Vote1 {
                    vote: self.vote(named, quorum_data(VIEW)),
                    state_vote: None,
                }),
            ),
            (
                "Vote2",
                ConsensusMessage::Vote2(self.vote(named, vote2_data(VIEW))),
            ),
            (
                "Certificate1",
                ConsensusMessage::Certificate1(certificate1(VIEW), named),
            ),
            (
                "Certificate2",
                ConsensusMessage::Certificate2(certificate2(VIEW), named),
            ),
            (
                "TimeoutCertificate",
                ConsensusMessage::TimeoutCertificate(timeout_certificate2(VIEW)),
            ),
            (
                "EpochChange",
                ConsensusMessage::EpochChange(EpochChangeMessage::validated(
                    certificate1(VIEW),
                    certificate2(VIEW),
                    proposal(VIEW),
                )),
            ),
            (
                "VidShareFragment",
                ConsensusMessage::VidShareFragment(SignedProposal::new(
                    vid_fragment,
                    self.signature.clone(),
                )),
            ),
            (
                "VidShareBroadcast",
                ConsensusMessage::VidShareBroadcast(vid_share),
            ),
            ("HighQc", ConsensusMessage::HighQc(certificate1(VIEW))),
            (
                "TimeoutCertificate3",
                ConsensusMessage::TimeoutCertificate3(self.timeout_certificate3.clone()),
            ),
            (
                "UpgradeProposal",
                ConsensusMessage::UpgradeProposal(SignedProposal::new(
                    upgrade_proposal,
                    self.signature.clone(),
                )),
            ),
            (
                "UpgradeVote",
                ConsensusMessage::UpgradeVote(self.vote(named, upgrade_data())),
            ),
            ("ReVote", ConsensusMessage::ReVote(self.revote.clone())),
        ];
        named_by(
            named,
            messages.map(|(kind, message)| (kind, MessageType::Consensus(message))),
        )
    }

    /// A timeout vote of either form, named by `named`.
    fn timeout_votes(
        &self,
        named: ConsensusPubKey,
    ) -> Vec<(&'static str, Message<TestTypesDualKey, Validated>)> {
        let data = TimeoutData2 {
            view: VIEW,
            epoch: Some(PAST_SWITCH_EPOCH),
        };
        let messages = [
            (
                "TimeoutVote",
                ConsensusMessage::TimeoutVote(TimeoutVoteMessage {
                    vote: self.vote(named, data),
                    evidence: None,
                }),
            ),
            (
                "TimeoutVote3",
                ConsensusMessage::TimeoutVote3(TimeoutVoteMessage3 {
                    signer: named,
                    signature: self.signature.clone(),
                    view: VIEW,
                    epoch: PAST_SWITCH_EPOCH,
                    lock: None,
                    evidence: None,
                }),
            ),
        ];
        named_by(
            named,
            messages.map(|(kind, message)| (kind, MessageType::Consensus(message))),
        )
    }

    /// A block message of either kind, named by `named`.
    fn block(
        &self,
        named: ConsensusPubKey,
    ) -> Vec<(&'static str, Message<TestTypesDualKey, Validated>)> {
        let transaction = TestTransaction::new(vec![1, 2, 3]);
        named_by(
            named,
            [
                (
                    "Transactions",
                    MessageType::Block(BlockMessage::Transactions(TransactionMessage {
                        view: VIEW,
                        transactions: vec![transaction.clone()],
                    })),
                ),
                (
                    "DedupManifest",
                    MessageType::Block(BlockMessage::DedupManifest(DedupManifest {
                        view: VIEW,
                        epoch: PAST_SWITCH_EPOCH,
                        hashes: vec![transaction.commit()],
                    })),
                ),
            ],
        )
    }

    /// A payload fetch request and response, and a proposal fetch response,
    /// named by `named`.
    fn fetches(
        &self,
        named: ConsensusPubKey,
    ) -> Vec<(&'static str, Message<TestTypesDualKey, Validated>)> {
        named_by(
            named,
            [
                (
                    "payload fetch request",
                    MessageType::PayloadFetch(PayloadFetchMessage::Req(Request::new(
                        VIEW,
                        PayloadRequestBody,
                    ))),
                ),
                (
                    "payload fetch response",
                    MessageType::PayloadFetch(PayloadFetchMessage::Res(Response::new(
                        VIEW,
                        PayloadResponseBody::NotAvailable,
                    ))),
                ),
                (
                    "proposal fetch response",
                    MessageType::ProposalFetch(ProposalFetchMessage::Response(Box::new(
                        SignedProposal::new(proposal(VIEW), self.signature.clone()),
                    ))),
                ),
            ],
        )
    }

    /// A vote for `data` at [`VIEW`], cast under `named`.
    fn vote<D: Voteable<TestTypesDualKey>>(
        &self,
        named: ConsensusPubKey,
        data: D,
    ) -> SimpleVote<TestTypesDualKey, D> {
        SimpleVote {
            signature: (named, self.signature.clone()),
            data,
            view_number: VIEW,
        }
    }
}

/// `messages`, each named by `named`, by kind.
fn named_by<const N: usize>(
    named: ConsensusPubKey,
    messages: [(&'static str, MessageType<TestTypesDualKey, Validated>); N],
) -> Vec<(&'static str, Message<TestTypesDualKey, Validated>)> {
    messages
        .into_iter()
        .map(|(kind, message_type)| {
            (
                kind,
                Message {
                    sender: named,
                    message_type,
                },
            )
        })
        .collect()
}

/// A consensus message naming `named`: a certificate of `view` that only this
/// test makes.
fn high_qc(named: ConsensusPubKey, view: ViewNumber) -> Message<TestTypesDualKey, Validated> {
    Message {
        sender: named,
        message_type: MessageType::Consensus(ConsensusMessage::HighQc(certificate1(view))),
    }
}

/// The data of a vote for a block of `view` that only this test makes.
fn quorum_data(view: ViewNumber) -> QuorumData2<TestTypesDualKey> {
    QuorumData2 {
        leaf_commit: Commitment::from_raw([*view as u8; 32]),
        epoch: Some(PAST_SWITCH_EPOCH),
        block_number: Some(*view),
    }
}

/// The data of a second vote for the block of [`quorum_data`].
fn vote2_data(view: ViewNumber) -> Vote2Data<TestTypesDualKey> {
    Vote2Data {
        leaf_commit: Commitment::from_raw([*view as u8; 32]),
        epoch: PAST_SWITCH_EPOCH,
        block_number: *view,
    }
}

/// A certificate for the block of [`quorum_data`], without signatures.
fn certificate1(view: ViewNumber) -> Certificate1<TestTypesDualKey> {
    let data = quorum_data(view);
    let commit = data.commit();
    Certificate1::new(data, commit, view, None, PhantomData)
}

/// A second certificate for the block of [`quorum_data`], without
/// signatures.
fn certificate2(view: ViewNumber) -> Certificate2<TestTypesDualKey> {
    let data = vote2_data(view);
    let commit = data.commit();
    Certificate2::new(data, commit, view, None, PhantomData)
}

/// A timeout certificate of the form without a lock for `view`, without
/// signatures.
fn timeout_certificate2(view: ViewNumber) -> TimeoutCertificate2<TestTypesDualKey> {
    let data = TimeoutData2 {
        view,
        epoch: Some(PAST_SWITCH_EPOCH),
    };
    let commit = data.commit();
    TimeoutCertificate2::new(data, commit, view, None, PhantomData)
}

/// A proposal of a block of `view` in [`PAST_SWITCH_EPOCH`].
fn proposal(view: ViewNumber) -> Proposal<TestTypesDualKey> {
    Proposal {
        block_header: TestBlockHeader {
            block_number: *view,
            payload_commitment: VidCommitment::default(),
            builder_commitment: BuilderCommitment::from_bytes([]),
            metadata: TestMetadata {
                num_transactions: 0,
            },
            timestamp: 0,
            timestamp_millis: 0,
            random: 0,
            version: Version { major: 0, minor: 1 },
            parent_leaf_commitment: [0; 32],
        },
        view_number: view,
        epoch: PAST_SWITCH_EPOCH,
        justify_qc: certificate1(view - 1),
        next_epoch_justify_qc: None,
        upgrade_certificate: None,
        view_change_evidence: None,
        next_drb_result: None,
        state_cert: None,
    }
}

/// An upgrade to the SLH-DSA version, voted on in [`PAST_SWITCH_EPOCH`].
fn upgrade_data() -> UpgradeProposalData2 {
    UpgradeProposalData2 {
        old_version: versions::TIMEOUT_EPOCH_VERSION,
        new_version: versions::SLH_DSA_VERSION,
        decide_by: VIEW + 10,
        new_version_hash: vec![1; 32],
        old_version_last_view: VIEW + 20,
        new_version_first_view: VIEW + 21,
        epoch: PAST_SWITCH_EPOCH,
    }
}

/// A VID share and one of its namespace fragments, of [`VIEW`] in
/// [`PAST_SWITCH_EPOCH`], for `recipient`: those of a test view, moved there.
async fn vid_share_and_fragment(
    recipient: ConsensusPubKey,
) -> (
    VidDisperseShare2<TestTypesDualKey>,
    AvidmGf2DisperseShareFragment<TestTypesDualKey>,
) {
    let test_data = TestData::new(1).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let share = test_data.views[0].vid_share_for(&node_key);
    let fragment = vid_fragments(&share)
        .next()
        .expect("a share has a namespace");
    let epoch = Some(PAST_SWITCH_EPOCH);
    let fragment = AvidmGf2DisperseShareFragment {
        view_number: VIEW,
        epoch,
        target_epoch: epoch,
        payload_commitment: fragment.payload_commitment,
        recipient_key: recipient,
        param: fragment.param,
        num_namespaces: fragment.num_namespaces,
        namespaces: fragment.namespaces,
    };
    let share = VidDisperseShare2 {
        view_number: VIEW,
        epoch,
        target_epoch: epoch,
        payload_commitment: share.payload_commitment,
        share: share.share,
        recipient_key: recipient,
        common: share.common,
    };
    (share, fragment)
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

/// Feed a vote collector of tally `S` the timeout votes in [`VIEW`] of every
/// node, signed by its BLS key, and those of one node fewer than threshold `Th`
/// asks for, signed by their SLH-DSA keys. They must form no certificate, and
/// one more SLH-DSA-signed vote must form one.
///
/// `vote` builds a node's vote, signed by its key of the scheme.
async fn assert_bls_signed_votes_add_no_weight<S, Th>(
    upgrade_lock: UpgradeLock<TestTypesDualKey>,
    vote: impl Fn(&Node, SchemeId) -> S::Vote,
) where
    S: Tally<TestTypesDualKey>,
    S::Vote: Ballot<Signer = ConsensusPubKey>,
    Th: Threshold<TestTypesDualKey>,
{
    let nodes: Vec<_> = (0..NUM_NODES).map(Node::new).collect();
    let (memberships, _leaf_fetcher) = memberships(&nodes, None);
    let membership = memberships
        .membership_for_epoch(PAST_SWITCH_EPOCH)
        .expect("setup: the stake table of the epoch is registered");
    // Every node has a stake of 1.
    let quorum = usize::try_from(Th::threshold(&membership)).expect("a small threshold");
    assert!(
        (1..=NUM_NODES).contains(&quorum),
        "setup: {quorum} nodes form a certificate"
    );
    let threshold = type_name::<Th>();
    let mut collector = VoteCollector::<TestTypesDualKey, S>::new(memberships, upgrade_lock);

    for node in &nodes {
        collector.accumulate_vote(vote(node, SchemeId::Bls));
    }
    for node in &nodes[..quorum - 1] {
        collector.accumulate_vote(vote(node, SchemeId::SlhDsa));
    }
    let formed = timeout(NO_CERTIFICATE, collector.next())
        .await
        .is_ok_and(|certificate| certificate.is_some());
    assert!(
        !formed,
        "in epoch {PAST_SWITCH_EPOCH}, BLS-signed timeout votes of every node and SLH-DSA-signed \
         ones of {} nodes formed a certificate of {threshold}",
        quorum - 1
    );

    collector.accumulate_vote(vote(&nodes[quorum - 1], SchemeId::SlhDsa));
    let certificate = timeout(CERTIFICATE, collector.next())
        .await
        .unwrap_or_else(|_| {
            panic!(
                "in epoch {PAST_SWITCH_EPOCH}, SLH-DSA-signed timeout votes of {quorum} nodes, \
                 beside BLS-signed ones, formed no certificate of {threshold} in time"
            )
        });
    assert!(
        certificate.is_some(),
        "in epoch {PAST_SWITCH_EPOCH}, SLH-DSA-signed timeout votes of {quorum} nodes, beside \
         BLS-signed ones, formed no certificate of {threshold}"
    );
}

/// `node`'s timeout vote for [`VIEW`] in [`PAST_SWITCH_EPOCH`], locked on
/// nothing but genesis and signed by its key of `scheme`.
fn timeout_ballot(
    node: &Node,
    scheme: SchemeId,
    upgrade_lock: &UpgradeLock<TestTypesDualKey>,
) -> TimeoutBallot<TestTypesDualKey> {
    let data = TimeoutData3 {
        view: VIEW,
        epoch: PAST_SWITCH_EPOCH,
        lock: None,
    };
    TimeoutVoteMessage3 {
        signer: node.key(scheme),
        signature: sign_vote(node, scheme, data, upgrade_lock),
        view: VIEW,
        epoch: PAST_SWITCH_EPOCH,
        lock: None,
        evidence: None,
    }
    .ballot()
    .expect("a vote locked on nothing but genesis is a ballot")
}

/// `node`'s timeout vote of the form without a lock for [`VIEW`] in
/// [`PAST_SWITCH_EPOCH`], signed by its key of `scheme`.
fn timeout2_vote(
    node: &Node,
    scheme: SchemeId,
    upgrade_lock: &UpgradeLock<TestTypesDualKey>,
) -> TimeoutVote2<TestTypesDualKey> {
    let data = TimeoutData2 {
        view: VIEW,
        epoch: Some(PAST_SWITCH_EPOCH),
    };
    SimpleVote {
        signature: (
            node.key(scheme),
            sign_vote(node, scheme, data.clone(), upgrade_lock),
        ),
        data,
        view_number: VIEW,
    }
}

/// `node`'s signature with its key of `scheme` over a vote for `data` at
/// [`VIEW`].
fn sign_vote<D: Voteable<TestTypesDualKey>>(
    node: &Node,
    scheme: SchemeId,
    data: D,
    upgrade_lock: &UpgradeLock<TestTypesDualKey>,
) -> ConsensusSignature {
    let commit = VersionedVoteData::<TestTypesDualKey, _>::new(data, VIEW, upgrade_lock)
        .expect("the vote data takes the version of the view")
        .commit();
    ConsensusPubKey::sign(&node.private_key, commit.as_ref(), scheme).expect("the key signs")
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

/// The connect info that a DA committee named by BLS keys holds for member
/// [`MEMBER`].
#[derive(Clone, Copy)]
enum DaCopy {
    /// The connect info of the member's validator record.
    Current,
    /// No connect info.
    Missing,
    /// Another x25519 key, at an address where nothing listens.
    Stale,
}

impl DaCopy {
    /// The connect info this copy holds for `node`.
    fn connect_info(self, node: &Node) -> Option<PeerConnectInfo> {
        match self {
            Self::Current => Some(node.info.clone()),
            Self::Missing => None,
            Self::Stale => Some(PeerConnectInfo {
                x25519_key: Keypair::generate().expect("a keypair").public_key(),
                p2p_addr: NetAddr::Inet(
                    Ipv4Addr::LOCALHOST.into(),
                    test_utils::reserve_tcp_port().expect("a free port"),
                ),
            }),
        }
    }

    /// The copy in a few words, for a failure message.
    fn describe(self) -> &'static str {
        match self {
            Self::Current => "with the connect info of the validator record",
            Self::Missing => "without connect info",
            Self::Stale => "with another x25519 key and address",
        }
    }
}

impl PastSwitch {
    /// The observer at [`PAST_SWITCH_EPOCH`], in a network whose DA
    /// committees name every node by its BLS key from [`SWITCH_EPOCH`] on, as
    /// a node's configuration does. Each node's DA copy holds the connect info
    /// of its validator record, but member [`MEMBER`]'s holds `copy`.
    ///
    /// The observer's network applies no epoch before [`PAST_SWITCH_EPOCH`],
    /// as a node that restarts there: it has never seen the member's BLS key in
    /// a stake table named by BLS keys.
    async fn with_bls_named_da(copy: DaCopy) -> Self {
        let nodes: Vec<_> = (0..NUM_NODES).map(Node::new).collect();
        let (membership, leaf_fetcher) = memberships(&nodes, None);
        name_da_by_bls_keys(&membership, &nodes, copy);
        let bls_key = nodes[MEMBER].bls_key;
        let stake_table = membership
            .stake_table_for_epoch(PAST_SWITCH_EPOCH)
            .expect("setup: the stake table of the epoch is registered");
        assert!(
            stake_table.da_stake(&bls_key).is_some() && stake_table.stake(&bls_key).is_none(),
            "setup: in epoch {PAST_SWITCH_EPOCH}, the DA committee names member {MEMBER} by its \
             BLS key, and the stake table does not"
        );
        let observer = &nodes[OBSERVER];
        let network = Cliquenet::create(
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
        let mut past = Self {
            nodes,
            membership,
            network,
            _leaf_fetcher: leaf_fetcher,
        };
        past.apply_epoch(PAST_SWITCH_EPOCH);
        past
    }
}

/// Name every node in the DA committees of `memberships` by its BLS key from
/// [`SWITCH_EPOCH`] on, as a node's configuration does. Each node's copy holds
/// the connect info of its validator record, but member [`MEMBER`]'s holds
/// `copy`.
fn name_da_by_bls_keys(
    memberships: &EpochMembershipCoordinator<TestTypesDualKey>,
    nodes: &[Node],
    copy: DaCopy,
) {
    let switch = memberships
        .stake_table_for_epoch(SWITCH_EPOCH)
        .expect("setup: the stake table of the switch epoch is registered");
    let da: Vec<_> = switch
        .da_stake_table()
        .map(|peer| {
            let index = nodes
                .iter()
                .position(|node| node.slh_dsa_key == peer.stake_table_entry.stake_key)
                .expect("setup: every DA member is a node, named by its SLH-DSA key");
            let node = &nodes[index];
            PeerConfig {
                stake_table_entry: node
                    .bls_key
                    .stake_table_entry(peer.stake_table_entry.stake_amount),
                connect_info: if index == MEMBER {
                    copy.connect_info(node)
                } else {
                    Some(node.info.clone())
                },
                ..peer.clone()
            }
        })
        .collect();
    assert_eq!(da.len(), NUM_NODES, "setup: every node is a DA member");
    memberships.membership().add_da_committee(SWITCH_EPOCH, da);
}

/// A message the observer unicasts to member [`MEMBER`]'s BLS key reaches
/// the member's network, which listens at the address of its validator
/// record. `copy` is the member's DA copy, for the failure message.
async fn assert_unicast_to_bls_key_reaches_member(past: &PastSwitch, copy: DaCopy) {
    let observer = &past.nodes[OBSERVER];
    let member = &past.nodes[MEMBER];
    let mut member_net = member.start_behind_the_switch(observer).await;
    let message = high_qc(observer.slh_dsa_key, VIEW);
    // Sent after the message, in the same slot, to the member's SLH-DSA key,
    // which only its validator record names.
    let marker = high_qc(observer.slh_dsa_key, VIEW + 1);

    let sender = past.network.sender();
    sender
        .unicast(VIEW, &member.bls_key, &message)
        .expect("the network should take the message");
    sender
        .unicast(VIEW, &member.slh_dsa_key, &marker)
        .expect("the network should take the marker");

    let received = received_until(&mut member_net, &marker.into_unchecked()).await;
    assert!(
        received.contains(&message.into_unchecked()),
        "with a DA copy {} of member {MEMBER}, the message to its BLS key did not reach it at the \
         address of its validator record before the marker; received: {received:#?}",
        copy.describe()
    );
}
