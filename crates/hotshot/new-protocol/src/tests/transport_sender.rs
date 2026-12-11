//! External and proposal fetch messages are bound to their transport source.
//!
//! Cliquenet authenticates the x25519 key of every connection. For external
//! and proposal fetch messages the receiver takes the sender from that
//! source: it accepts the message whatever key it names, and gives every key
//! its peer map binds to the source. Every other message must still name a
//! key the source holds. A node answers a proposal fetch request only when the
//! request's key is one of the source's keys, and sends the answer to that
//! key.

use std::{collections::BTreeSet, net::Ipv4Addr, time::Duration};

use cliquenet::noise::Protocol;
use hotshot_example_types::node_types::TestTypes;
use hotshot_metrics::NoMetrics;
use hotshot_types::{
    PeerConnectInfo,
    addr::NetAddr,
    consensus_signature::ConsensusPrivKey,
    data::{EpochNumber, ViewNumber},
    message::{EXTERNAL_MESSAGE_VERSION, MessageKind},
    signature_key::BLSPubKey,
    traits::signature_key::SignatureKey,
    x25519::{self, Keypair},
};
use tokio::time::timeout;

use super::common::{
    assertions::{any, is_proposal_paired},
    coordinator_builder::build_genesis_cert1,
    harness::TestHarness,
    signing::test_signer,
    utils::{TestData, TestView},
};
use crate::{
    helpers::test_upgrade_lock,
    message::{
        ConsensusMessage, Message, MessageType, ProposalFetchMessage, ProposalFetchRequest,
        Unchecked, Validated,
    },
    network::{Cliquenet, Inbound, NetworkError, Sender},
};

// Network: which messages a node accepts, and the source keys it gives them.

/// An external message from a peer is accepted whatever key it names, and
/// carries the key the receiver holds for its source. Both framings of an
/// external message on the wire count.
#[tokio::test(flavor = "multi_thread")]
async fn an_external_message_naming_an_unknown_key_is_received_from_a_known_source() {
    let [receiver, source, unknown] = [0, 1, 5].map(key);
    let (receiver_keypair, receiver_info) = identity();
    let (source_keypair, source_info) = identity();
    let mut receiver_net = cliquenet(
        receiver,
        receiver_keypair,
        &receiver_info,
        vec![(source, source_info.clone())],
    )
    .await;
    let source_net = cliquenet(
        source,
        source_keypair,
        &source_info,
        vec![(receiver, receiver_info)],
    )
    .await;

    for (message, data) in [
        (
            external(unknown, b"hotshot-types frame"),
            "hotshot-types frame",
        ),
        (native_external(unknown, b"own frame"), "own frame"),
    ] {
        let inbound = deliver(source_net.sender(), &mut receiver_net, receiver, &message)
            .await
            .unwrap_or_else(|err| panic!("the {data} message is rejected: {err}"));
        assert_eq!(
            inbound.message.message_type,
            MessageType::External(data.as_bytes().to_vec())
        );
        assert_eq!(
            key_set(&inbound.source_keys),
            BTreeSet::from([source]),
            "the {data} message carries the source's key"
        );
    }
}

/// A validator that rotated its signing key holds its old and its new key
/// under one x25519 key. An external message from it carries both, whichever
/// key it names.
#[tokio::test(flavor = "multi_thread")]
async fn an_external_message_from_a_source_with_two_keys_carries_both() {
    let [receiver, old, new, unknown] = [0, 1, 2, 5].map(key);
    let (receiver_keypair, receiver_info) = identity();
    let (source_keypair, source_info) = identity();
    let mut receiver_net = cliquenet(
        receiver,
        receiver_keypair,
        &receiver_info,
        vec![(old, source_info.clone()), (new, source_info.clone())],
    )
    .await;
    let source_net = cliquenet(
        new,
        source_keypair,
        &source_info,
        vec![(receiver, receiver_info)],
    )
    .await;

    for named in [old, new, unknown] {
        let inbound = deliver(
            source_net.sender(),
            &mut receiver_net,
            receiver,
            &external(named, b"rotated"),
        )
        .await
        .unwrap_or_else(|err| panic!("the message naming {named} is rejected: {err}"));
        assert_eq!(
            key_set(&inbound.source_keys),
            BTreeSet::from([old, new]),
            "the message naming {named} carries both keys of its source"
        );
    }
}

/// An external message a node sends itself carries the node's own key,
/// whatever key it names.
#[tokio::test(flavor = "multi_thread")]
async fn an_external_message_the_node_sends_itself_carries_its_own_key() {
    let [node, unknown] = [0, 5].map(key);
    let (keypair, info) = identity();
    let mut network = cliquenet(node, keypair, &info, vec![]).await;
    let sender = network.sender().clone();

    let inbound = deliver(
        &sender,
        &mut network,
        node,
        &external(unknown, b"to myself"),
    )
    .await
    .unwrap_or_else(|err| panic!("the message is rejected: {err}"));

    assert_eq!(
        inbound.message.message_type,
        MessageType::External(b"to myself".to_vec())
    );
    assert_eq!(key_set(&inbound.source_keys), BTreeSet::from([node]));
}

/// A proposal fetch response from a peer is accepted whatever key it names,
/// and carries the key the receiver holds for its source.
#[tokio::test(flavor = "multi_thread")]
async fn a_proposal_fetch_response_naming_an_unknown_key_is_received_from_a_known_source() {
    let test_data = TestData::new(1).await;
    let proposal = test_data.views[0].proposal.clone();
    let [receiver, source, unknown] = [0, 1, 5].map(key);
    let (receiver_keypair, receiver_info) = identity();
    let (source_keypair, source_info) = identity();
    let mut receiver_net = cliquenet(
        receiver,
        receiver_keypair,
        &receiver_info,
        vec![(source, source_info.clone())],
    )
    .await;
    let source_net = cliquenet(
        source,
        source_keypair,
        &source_info,
        vec![(receiver, receiver_info)],
    )
    .await;
    let message_type =
        MessageType::ProposalFetch(ProposalFetchMessage::Response(Box::new(proposal)));
    let message = Message::<TestTypes, Validated> {
        sender: unknown,
        message_type: message_type.clone(),
    };

    let inbound = deliver(source_net.sender(), &mut receiver_net, receiver, &message)
        .await
        .unwrap_or_else(|err| panic!("the response is rejected: {err}"));

    assert_eq!(inbound.message.message_type, message_type.into_unchecked());
    assert_eq!(key_set(&inbound.source_keys), BTreeSet::from([source]));
}

/// A proposal fetch request that a peer forwards with another peer's key on
/// its envelope is accepted, and carries the key of the peer it came from,
/// not the key it names.
#[tokio::test(flavor = "multi_thread")]
async fn a_proposal_fetch_request_naming_another_peers_key_is_received_with_the_sources_key() {
    let [receiver, source, other] = [0, 1, 2].map(key);
    let (receiver_keypair, receiver_info) = identity();
    let (source_keypair, source_info) = identity();
    let (_, other_info) = identity();
    let mut receiver_net = cliquenet(
        receiver,
        receiver_keypair,
        &receiver_info,
        vec![(source, source_info.clone()), (other, other_info)],
    )
    .await;
    let source_net = cliquenet(
        source,
        source_keypair,
        &source_info,
        vec![(receiver, receiver_info)],
    )
    .await;
    let request = signed_request(ViewNumber::new(3), 2);
    let message_type = MessageType::ProposalFetch(ProposalFetchMessage::Request(request));
    let message = Message::<TestTypes, Validated> {
        sender: other,
        message_type: message_type.clone(),
    };

    let inbound = deliver(source_net.sender(), &mut receiver_net, receiver, &message)
        .await
        .unwrap_or_else(|err| panic!("the request is rejected: {err}"));

    assert_eq!(inbound.message.message_type, message_type.into_unchecked());
    assert_eq!(key_set(&inbound.source_keys), BTreeSet::from([source]));
}

/// A consensus message must name a key its source holds: one naming a key
/// the receiver does not know is rejected.
#[tokio::test(flavor = "multi_thread")]
async fn a_consensus_message_naming_an_unknown_key_is_rejected() {
    let test_data = TestData::new(1).await;
    let [receiver, source, unknown] = [0, 1, 5].map(key);
    let (receiver_keypair, receiver_info) = identity();
    let (source_keypair, source_info) = identity();
    let mut receiver_net = cliquenet(
        receiver,
        receiver_keypair,
        &receiver_info,
        vec![(source, source_info.clone())],
    )
    .await;
    let source_net = cliquenet(
        source,
        source_keypair,
        &source_info,
        vec![(receiver, receiver_info)],
    )
    .await;

    let result = deliver(
        source_net.sender(),
        &mut receiver_net,
        receiver,
        &high_qc(unknown, &test_data.views[0]),
    )
    .await;

    assert_rejected(result, source_info.x25519_key);
}

/// A consensus message naming another peer's key is rejected: that peer is
/// reached under another x25519 key.
#[tokio::test(flavor = "multi_thread")]
async fn a_consensus_message_naming_another_peers_key_is_rejected() {
    let test_data = TestData::new(1).await;
    let [receiver, source, other] = [0, 1, 2].map(key);
    let (receiver_keypair, receiver_info) = identity();
    let (source_keypair, source_info) = identity();
    let (_, other_info) = identity();
    let mut receiver_net = cliquenet(
        receiver,
        receiver_keypair,
        &receiver_info,
        vec![(source, source_info.clone()), (other, other_info)],
    )
    .await;
    let source_net = cliquenet(
        source,
        source_keypair,
        &source_info,
        vec![(receiver, receiver_info)],
    )
    .await;

    let result = deliver(
        source_net.sender(),
        &mut receiver_net,
        receiver,
        &high_qc(other, &test_data.views[0]),
    )
    .await;

    assert_rejected(result, source_info.x25519_key);
}

/// A consensus message from a source with two keys carries only the key it
/// names: binding to the source is for external and proposal fetch messages.
#[tokio::test(flavor = "multi_thread")]
async fn a_consensus_message_from_a_source_with_two_keys_carries_only_the_named_key() {
    let test_data = TestData::new(1).await;
    let [receiver, old, new] = [0, 1, 2].map(key);
    let (receiver_keypair, receiver_info) = identity();
    let (source_keypair, source_info) = identity();
    let mut receiver_net = cliquenet(
        receiver,
        receiver_keypair,
        &receiver_info,
        vec![(old, source_info.clone()), (new, source_info.clone())],
    )
    .await;
    let source_net = cliquenet(
        new,
        source_keypair,
        &source_info,
        vec![(receiver, receiver_info)],
    )
    .await;

    let inbound = deliver(
        source_net.sender(),
        &mut receiver_net,
        receiver,
        &high_qc(new, &test_data.views[0]),
    )
    .await
    .unwrap_or_else(|err| panic!("the message is rejected: {err}"));

    assert_eq!(inbound.source_keys, vec![new]);
}

/// A source that the transport accepts but no key of the peer map is bound
/// to is rejected for every kind of message, whatever key it names: also the
/// receiver's own.
#[tokio::test(flavor = "multi_thread")]
async fn messages_from_a_source_without_a_key_are_rejected() {
    let test_data = TestData::new(1).await;
    let [receiver, source, unknown] = [0, 1, 5].map(key);
    let (receiver_keypair, receiver_info) = identity();
    let (source_keypair, source_info) = identity();
    let mut receiver_net =
        cliquenet_without_peer_keys(receiver, receiver_keypair, &receiver_info, &[&source_info])
            .await;
    let source_net = cliquenet(
        source,
        source_keypair,
        &source_info,
        vec![(receiver, receiver_info)],
    )
    .await;
    let response = Message::<TestTypes, Validated> {
        sender: unknown,
        message_type: MessageType::ProposalFetch(ProposalFetchMessage::Response(Box::new(
            test_data.views[0].proposal.clone(),
        ))),
    };

    for message in [
        external(unknown, b"unbound"),
        external(receiver, b"unbound"),
        response,
        high_qc(unknown, &test_data.views[0]),
    ] {
        let result = deliver(source_net.sender(), &mut receiver_net, receiver, &message).await;
        assert_rejected(result, source_info.x25519_key);
    }
}

// Coordinator: which proposal fetch requests a node answers, and to whom.

/// A node answers a proposal fetch request whose key is one of its source's
/// keys, also when the envelope names another of them, and sends the answer
/// to the request's key.
///
/// The two keys have addresses of their own here, so where the answer
/// arrives shows which key it went to.
#[tokio::test(flavor = "multi_thread")]
async fn a_proposal_fetch_request_from_one_of_the_sources_keys_is_answered_to_the_requests_key() {
    let test_data = TestData::new(3).await;
    let test_view = &test_data.views[2];
    let view = test_view.view_number;
    let mut harness = node_holding(test_view).await;
    let requester = LatePeer::node(1);
    let named = LatePeer::node(2);
    harness.add_peer(requester.key, requester.info.clone());
    harness.add_peer(named.key, named.info.clone());

    deliver_request(
        &mut harness,
        named.key,
        signed_request(view, 1),
        vec![named.key, requester.key],
    );

    let slot = harness.current_view();
    let [to_requester, to_named] = received_before_marker(&harness, [requester, named], slot).await;
    assert_eq!(
        answered_views(&to_requester),
        BTreeSet::from([view]),
        "the request's key gets the proposal; received: {to_requester:#?}"
    );
    assert!(
        answered_views(&to_named).is_empty(),
        "the key on the envelope gets the proposal; received: {to_named:#?}"
    );
}

/// A node does not answer a proposal fetch request whose key is not one of
/// its source's keys: another peer replays a validly signed request, in an
/// envelope that names the request's key. The replaying peer's own request
/// is answered.
#[tokio::test(flavor = "multi_thread")]
async fn a_proposal_fetch_request_replayed_by_another_source_is_not_answered() {
    let test_data = TestData::new(3).await;
    let test_view = &test_data.views[2];
    let view = test_view.view_number;
    let mut harness = node_holding(test_view).await;
    let signer = LatePeer::node(1);
    let replayer = LatePeer::node(2);
    harness.add_peer(signer.key, signer.info.clone());
    harness.add_peer(replayer.key, replayer.info.clone());

    deliver_request(
        &mut harness,
        signer.key,
        signed_request(view, 1),
        vec![replayer.key],
    );
    deliver_request(
        &mut harness,
        replayer.key,
        signed_request(view, 2),
        vec![replayer.key],
    );

    let slot = harness.current_view();
    let [to_signer, to_replayer] = received_before_marker(&harness, [signer, replayer], slot).await;
    assert!(
        answered_views(&to_signer).is_empty(),
        "the replayed request is answered; received: {to_signer:#?}"
    );
    assert_eq!(
        answered_views(&to_replayer),
        BTreeSet::from([view]),
        "setup: the node answers the replaying peer's own request; received: {to_replayer:#?}"
    );
}

/// A proposal fetch request whose key is one of the source's keys still needs
/// a valid signature for that key.
#[tokio::test(flavor = "multi_thread")]
async fn a_proposal_fetch_request_with_a_bad_signature_is_not_answered() {
    let test_data = TestData::new(3).await;
    let test_view = &test_data.views[2];
    let view = test_view.view_number;
    let mut harness = node_holding(test_view).await;
    let requester = LatePeer::node(1);
    let other = LatePeer::node(2);
    harness.add_peer(requester.key, requester.info.clone());
    harness.add_peer(other.key, other.info.clone());
    let mut forged = signed_request(view, 1);
    forged.signature = signed_request(view, 2).signature;

    deliver_request(&mut harness, requester.key, forged, vec![requester.key]);
    deliver_request(
        &mut harness,
        other.key,
        signed_request(view, 2),
        vec![other.key],
    );

    let slot = harness.current_view();
    let [to_requester, to_other] = received_before_marker(&harness, [requester, other], slot).await;
    assert!(
        answered_views(&to_requester).is_empty(),
        "the forged request is answered; received: {to_requester:#?}"
    );
    assert_eq!(
        answered_views(&to_other),
        BTreeSet::from([view]),
        "setup: the node answers a valid request; received: {to_other:#?}"
    );
}

// Helpers.

/// Networks handshake only with networks of the same name.
const NETWORK_NAME: &str = "test-transport-sender";

/// How long a test waits for a message to arrive.
const ARRIVAL: Duration = Duration::from_secs(10);

/// The key pair of the test node with index `i`.
fn key_pair(i: u64) -> (BLSPubKey, ConsensusPrivKey) {
    BLSPubKey::generated_from_seed_indexed([0; 32], i)
}

/// The key of the test node with index `i`.
fn key(i: u64) -> BLSPubKey {
    key_pair(i).0
}

/// A fresh x25519 keypair and the connect info that reaches it.
fn identity() -> (Keypair, PeerConnectInfo) {
    let keypair = Keypair::generate().expect("keypair generation should succeed");
    let port = test_utils::reserve_tcp_port().expect("OS should have ephemeral ports available");
    let info = PeerConnectInfo {
        x25519_key: keypair.public_key(),
        p2p_addr: NetAddr::Inet(Ipv4Addr::LOCALHOST.into(), port),
    };
    (keypair, info)
}

/// A network signing as `key`, at `info`, whose peer map is `peers`.
async fn cliquenet(
    key: BLSPubKey,
    keypair: Keypair,
    info: &PeerConnectInfo,
    peers: Vec<(BLSPubKey, PeerConnectInfo)>,
) -> Cliquenet<TestTypes> {
    Cliquenet::create(
        NETWORK_NAME,
        key,
        keypair,
        info.p2p_addr.clone(),
        peers,
        None,
        test_upgrade_lock(),
        Box::new(NoMetrics),
    )
    .await
    .expect("cliquenet creation should succeed")
}

/// A network signing as `key`, at `info`, whose transport accepts `parties`
/// but whose peer map binds no key to any of them.
async fn cliquenet_without_peer_keys(
    key: BLSPubKey,
    keypair: Keypair,
    info: &PeerConnectInfo,
    parties: &[&PeerConnectInfo],
) -> Cliquenet<TestTypes> {
    let config = cliquenet::Config::builder()
        .name(NETWORK_NAME)
        .keypair(keypair.into())
        .bind(info.p2p_addr.clone())
        .parties(
            parties
                .iter()
                .map(|party| (party.x25519_key.into(), party.p2p_addr.clone())),
        )
        .noise_protocols([(1.into(), Protocol::IK_25519_AesGcm_Blake2s)])
        .build();
    Cliquenet::create_with_config(
        key,
        test_upgrade_lock(),
        config,
        Vec::new(),
        Box::new(NoMetrics),
    )
    .await
    .expect("cliquenet creation should succeed")
}

/// `from` unicasts `message` to `to_key`, and this is what `to` makes of the
/// next message that arrives.
async fn deliver(
    from: &Sender<TestTypes>,
    to: &mut Cliquenet<TestTypes>,
    to_key: BLSPubKey,
    message: &Message<TestTypes, Validated>,
) -> Result<Inbound<TestTypes>, NetworkError> {
    from.unicast(ViewNumber::new(1), &to_key, message)
        .expect("the network should take the message");
    timeout(ARRIVAL, to.receive())
        .await
        .unwrap_or_else(|_| panic!("no message arrived for {to_key}"))
}

/// The receiver rejected a message from the source with x25519 key `source`.
fn assert_rejected(result: Result<Inbound<TestTypes>, NetworkError>, source: x25519::PublicKey) {
    match result {
        Err(NetworkError::InvalidSender { src, .. }) => assert_eq!(src, source),
        other => panic!("the message should be rejected as from an invalid sender: {other:?}"),
    }
}

/// `keys` as a set: the order of source keys is unspecified.
fn key_set(keys: &[BLSPubKey]) -> BTreeSet<BLSPubKey> {
    keys.iter().copied().collect()
}

/// An external message as a node frames it for the wire: a hotshot-types
/// message at the external message version, which names `named`. The network
/// sends the bytes of an external message as they are.
fn external(named: BLSPubKey, data: &[u8]) -> Message<TestTypes, Validated> {
    let framed = hotshot_types::message::Message::<TestTypes> {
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

/// An external message in the new protocol's own framing, which names `named`.
fn native_external(named: BLSPubKey, data: &[u8]) -> Message<TestTypes, Validated> {
    let framed = Message::<TestTypes, Validated> {
        sender: named,
        message_type: MessageType::External(data.to_vec()),
    };
    let bytes = test_upgrade_lock::<TestTypes>()
        .serialize(&framed)
        .expect("the external message should serialize");
    Message {
        sender: named,
        message_type: MessageType::External(bytes),
    }
}

/// A consensus message naming `named`: the certificate of `view`.
fn high_qc(named: BLSPubKey, view: &TestView) -> Message<TestTypes, Validated> {
    Message {
        sender: named,
        message_type: MessageType::Consensus(ConsensusMessage::HighQc(view.cert1.clone())),
    }
}

/// A proposal fetch request for `view`, signed by the test node with index
/// `i` and naming its key.
fn signed_request(view: ViewNumber, i: u64) -> ProposalFetchRequest<TestTypes> {
    ProposalFetchRequest::new(view, &test_signer(&key_pair(i).1), EpochNumber::genesis())
        .expect("the request should be signed")
}

/// A harness node that holds the proposal of `test_view`, and is in its view.
async fn node_holding(test_view: &TestView) -> TestHarness {
    let mut harness = TestHarness::new(0).await;
    let node_key = harness.connect_info().0;
    for fragment in test_view.vid_share_inputs(&node_key) {
        harness.message(fragment);
    }
    harness.message(test_view.proposal_input());
    harness
        .process_until_output(|outputs| any(outputs, is_proposal_paired))
        .await;
    assert_eq!(
        harness.current_view(),
        test_view.view_number,
        "setup: the node is in the view of the proposal it holds"
    );
    harness
}

/// Give `harness` a proposal fetch request in an envelope that names `named`,
/// from a transport source the node's peer map binds `source_keys` to.
fn deliver_request(
    harness: &mut TestHarness,
    named: BLSPubKey,
    request: ProposalFetchRequest<TestTypes>,
    source_keys: Vec<BLSPubKey>,
) {
    let message = Message::<TestTypes, Unchecked> {
        sender: named,
        message_type: MessageType::ProposalFetch(ProposalFetchMessage::Request(request)),
    };
    let inbound = Inbound {
        message,
        source_keys,
    };
    if let Some(input) = harness.coordinator_mut().on_network_message(inbound) {
        harness.apply_and_process(input);
    }
}

/// The views of the proposals in the proposal fetch responses among
/// `received`, each listed once: delivery is at least once.
fn answered_views(received: &[Message<TestTypes, Unchecked>]) -> BTreeSet<ViewNumber> {
    received
        .iter()
        .filter_map(|message| match &message.message_type {
            MessageType::ProposalFetch(ProposalFetchMessage::Response(proposal)) => {
                Some(proposal.data.view_number)
            },
            _ => None,
        })
        .collect()
}

/// A test node that starts listening only when told to, so it receives what
/// the harness node queued for it before then.
struct LatePeer {
    key: BLSPubKey,
    keypair: Keypair,
    info: PeerConnectInfo,
}

impl LatePeer {
    /// The test node with index `i`, at an address of its own.
    fn node(i: u64) -> Self {
        let (key, private_key) = key_pair(i);
        let keypair = Keypair::derive_from::<BLSPubKey>(&private_key).unwrap();
        let port = test_utils::reserve_tcp_port().unwrap();
        let info = PeerConnectInfo {
            x25519_key: keypair.public_key(),
            p2p_addr: NetAddr::Inet(Ipv4Addr::LOCALHOST.into(), port),
        };
        Self { key, keypair, info }
    }

    /// Start listening, with `harness_node` as the only party.
    async fn start(self, harness_node: (BLSPubKey, PeerConnectInfo)) -> Cliquenet<TestTypes> {
        // Same name as the harness's network: it is part of the handshake.
        Cliquenet::create(
            "test-harness",
            self.key,
            self.keypair,
            self.info.p2p_addr,
            [harness_node],
            None,
            test_upgrade_lock(),
            Box::new(NoMetrics),
        )
        .await
        .unwrap()
    }
}

/// Broadcast a marker from `harness` at `slot`, start each of `peers`, and
/// return what each receives before the marker: every message still queued
/// for it at a lower slot, and those sent to it earlier at `slot`.
async fn received_before_marker<const N: usize>(
    harness: &TestHarness,
    peers: [LatePeer; N],
    slot: ViewNumber,
) -> [Vec<Message<TestTypes, Unchecked>>; N] {
    let harness_node = harness.connect_info();
    // A certificate at view 0, which no message under test carries.
    let marker_cert = build_genesis_cert1(harness.coordinator().last_decided_leaf());
    let marker = Message {
        sender: harness_node.0,
        message_type: MessageType::Consensus(ConsensusMessage::HighQc(marker_cert.clone())),
    };
    harness
        .coordinator()
        .network()
        .sender()
        .broadcast(slot, &marker)
        .unwrap();

    let mut all = Vec::new();
    for peer in peers {
        let mut network = peer.start(harness_node.clone()).await;
        let mut received = Vec::new();
        loop {
            let message = timeout(Duration::from_secs(30), network.receive())
                .await
                .expect("the marker should arrive")
                .unwrap()
                .message;
            if matches!(
                &message.message_type,
                MessageType::Consensus(ConsensusMessage::HighQc(cert)) if *cert == marker_cert
            ) {
                break;
            }
            received.push(message);
        }
        all.push(received);
    }
    all.try_into()
        .unwrap_or_else(|_| unreachable!("one list per peer"))
}
