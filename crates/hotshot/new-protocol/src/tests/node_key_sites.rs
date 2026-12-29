//! Where a node uses its own key and no other test notices a wrong one.
//!
//! The network rejects a message whose sender is not the peer it came from,
//! and other tests check most of what a node signs and sends. These tests
//! cover the rest: the key a certificate message names, the senders of a
//! certificate hint and of the messages that fetch the certificate, of an
//! epoch change sent to a lagging voter and of a payload refusal, the node's
//! own VID share, the peers a payload fetch asks, and the stake check before
//! a vote. They pass with the key the node holds today, and must still pass
//! when the node asks its signer for the key instead.

use std::{
    collections::BTreeSet,
    net::Ipv4Addr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use hotshot_example_types::node_types::TestTypes;
use hotshot_metrics::NoMetrics;
use hotshot_types::{
    PeerConnectInfo,
    addr::NetAddr,
    consensus_signature::ConsensusPrivKey,
    data::{EpochNumber, ViewNumber},
    message::UpgradeLock,
    signature_key::BLSPubKey,
    traits::signature_key::SignatureKey,
    x25519::Keypair,
};
use tokio::time::timeout;
use versions::{NEW_PROTOCOL_VERSION, Upgrade};

use super::common::{
    assertions::{
        any, is_block_reconstructed, is_cert1, is_cert2, is_epoch_root_certificates,
        is_proposal_paired, is_state_validated,
    },
    coordinator_builder::build_genesis_cert1,
    harness::TestHarness,
    utils::{ConsensusHarness, TestData, TestView},
};
use crate::{
    cert_fetch::FETCH_GRACE,
    consensus::{ConsensusInput, ConsensusOutput},
    helpers::test_upgrade_lock,
    message::{
        ConsensusMessage, EpochChangeMessage, Message, MessageType, Unchecked, Validated,
        certificate::{
            CertificateFetchMessage, CertificateId, EpochRootCertificate1, FetchedCertificate,
        },
        fetch::Request,
        payload::{PayloadFetchMessage, PayloadRequestBody, PayloadResponseBody},
    },
    network::Cliquenet,
};

/// Threshold for SuccessThreshold with 10 nodes of stake 1: (10*2)/3 + 1 = 7.
const THRESHOLD: u64 = 7;

/// A node outside the stake tables of the test memberships, which hold the
/// test nodes 0 to 9.
const OUTSIDER: u64 = 10;

/// The key pair of the test node with index `i`.
fn key_pair(i: u64) -> (BLSPubKey, ConsensusPrivKey) {
    BLSPubKey::generated_from_seed_indexed([0; 32], i)
}

/// A node sends certificate messages under its own key and names its own key
/// in them, and refuses a payload request under its own key.
#[tokio::test(flavor = "multi_thread")]
async fn certificates_and_payload_refusals_name_the_node_as_sender() {
    let test_data = TestData::new(1).await;
    let certified = &test_data.views[0];
    let node_key = key_pair(0).0;
    let mut harness = TestHarness::new(0).await;
    let peer = LatePeer::node(1);
    harness.add_peer(peer.key, peer.info.clone());
    let (view, epoch) = (ViewNumber::new(3), EpochNumber::genesis());
    harness.set_view(view, epoch);

    let coordinator = harness.coordinator_mut();
    coordinator
        .process_consensus_output(ConsensusOutput::ViewChanged(view, epoch))
        .unwrap();
    // A node answers payload requests only for a while after a timeout.
    coordinator
        .process_consensus_output(ConsensusOutput::ViewTimedOut(view))
        .unwrap();
    coordinator
        .process_consensus_output(ConsensusOutput::SendCertificate1(certified.cert1.clone()))
        .unwrap();
    coordinator
        .process_consensus_output(ConsensusOutput::SendCertificate2(certified.cert2.clone()))
        .unwrap();
    // The node holds no payload of view 2, so it refuses.
    harness.message(Message::<TestTypes, Validated> {
        sender: peer.key,
        message_type: MessageType::PayloadFetch(PayloadFetchMessage::Req(Request::new(
            ViewNumber::new(2),
            PayloadRequestBody,
        ))),
    });

    let received = received_before_marker(&harness, peer, view).await;
    let mut kinds = BTreeSet::new();
    for message in &received {
        let (kind, named) = match &message.message_type {
            MessageType::Consensus(ConsensusMessage::Certificate1(_, key)) => {
                ("certificate1", Some(key))
            },
            MessageType::Consensus(ConsensusMessage::Certificate2(_, key)) => {
                ("certificate2", Some(key))
            },
            MessageType::PayloadFetch(PayloadFetchMessage::Res(response))
                if *response.body() == PayloadResponseBody::NotAvailable =>
            {
                ("payload refusal", None)
            },
            _ => continue,
        };
        assert_eq!(message.sender, node_key, "the {kind} is sent by the node");
        if let Some(named) = named {
            assert_eq!(*named, node_key, "the {kind} names the node's key");
        }
        kinds.insert(kind);
    }
    assert_eq!(
        kinds,
        BTreeSet::from(["certificate1", "certificate2", "payload refusal"]),
        "every kind arrives; received: {received:#?}"
    );
}

/// A node that obtains a Certificate2 it does not relay broadcasts a hint for
/// it, and sends the certificate to a peer that asks, once however often the
/// peer asks. Both go out under the node's own key.
#[tokio::test(flavor = "multi_thread")]
async fn a_withheld_certificate2_is_announced_and_served_once() {
    let test_data = TestData::new(1).await;
    let certified = &test_data.views[0];
    let id = CertificateId::of_certificate2(&certified.cert2);
    let node_key = key_pair(0).0;
    let mut harness = TestHarness::new(0).await;
    harness
        .coordinator_mut()
        .consensus_mut()
        .withhold_certificates_from(EpochNumber::genesis());
    let peer = LatePeer::node(1);
    harness.add_peer(peer.key, peer.info.clone());

    harness.apply_and_process(certified.cert2_input());
    for _ in 0..2 {
        harness.message(Message::<TestTypes, Validated> {
            sender: peer.key,
            message_type: MessageType::CertificateFetch(CertificateFetchMessage::Request(id)),
        });
    }

    let slot = harness.current_view().max(certified.view_number);
    let received = received_before_marker(&harness, peer, slot).await;
    let mut hints = Vec::new();
    let mut served = Vec::new();
    for message in &received {
        match &message.message_type {
            MessageType::CertificateFetch(CertificateFetchMessage::Hint(id)) => {
                hints.push((message.sender, *id))
            },
            MessageType::CertificateFetch(CertificateFetchMessage::Response(
                FetchedCertificate::Certificate2(cert2),
            )) => served.push((message.sender, cert2.clone())),
            _ => {},
        }
    }
    assert_eq!(hints, [(node_key, id)], "received: {received:#?}");
    assert_eq!(served, [(node_key, certified.cert2.clone())]);
    assert!(
        !received.iter().any(|m| matches!(
            m.message_type,
            MessageType::Consensus(ConsensusMessage::Certificate2(..))
        )),
        "the certificate itself is not broadcast"
    );
}

/// A node told of a Certificate2 it lacks asks the announcer for it, once and
/// under its own key, and takes the answer as it takes a relayed certificate.
/// An answer it did not ask for it drops.
#[tokio::test(flavor = "multi_thread")]
async fn a_hinted_certificate2_is_asked_for_and_only_then_accepted() {
    let certified = TestData::new(1).await.views.swap_remove(0);
    let answer = FetchedCertificate::Certificate2(certified.cert2);

    asked_for_and_only_then_accepted(answer, is_cert2).await;
}

/// The same holds of a Certificate1.
#[tokio::test(flavor = "multi_thread")]
async fn a_hinted_certificate1_is_asked_for_and_only_then_accepted() {
    let certified = TestData::new(1).await.views.swap_remove(0);
    let answer = FetchedCertificate::Certificate1(certified.cert1);

    asked_for_and_only_then_accepted(answer, is_cert1).await;
}

/// The same holds of the `Certificate1` of an epoch root, which comes with
/// its state certificate. The node stores the state certificate, which it
/// needs to propose on the root, also after a restart.
#[tokio::test(flavor = "multi_thread")]
async fn a_hinted_epoch_root_certificate1_is_asked_for_and_only_then_accepted() {
    let root = TestData::epoch_root().await;
    let state_cert = root.state_cert.unwrap();
    let answer = FetchedCertificate::EpochRootCertificate1(Box::new(EpochRootCertificate1 {
        cert1: root.cert1,
        state_cert: state_cert.clone(),
    }));

    let mut harness = asked_for_and_only_then_accepted(answer, is_epoch_root_certificates).await;

    harness.process_for(Duration::from_millis(200)).await;
    assert_eq!(
        harness.storage().state_cert_cloned().await,
        Some(state_cert)
    );
}

/// A node that asked for the `Certificate1` of an epoch root drops it if it
/// comes without its state certificate: with the certificate alone it could
/// lock on the root but not propose on it.
#[tokio::test(flavor = "multi_thread")]
async fn an_epoch_root_certificate1_without_its_state_certificate_is_dropped() {
    let root = TestData::epoch_root().await;
    let id = CertificateId::of_certificate1(&root.cert1);
    let mut harness = TestHarness::new(0).await;
    let peer = LatePeer::node(1);
    harness.add_peer(peer.key, peer.info.clone());
    let from_peer = |fetch| Message::<TestTypes, Validated> {
        sender: peer.key,
        message_type: MessageType::CertificateFetch(fetch),
    };

    harness.message(from_peer(CertificateFetchMessage::Hint(id)));
    harness.process_for(2 * FETCH_GRACE).await;
    harness.message(from_peer(CertificateFetchMessage::Response(
        FetchedCertificate::Certificate1(root.cert1.clone()),
    )));
    let inputs = harness.process_for(Duration::from_secs(1)).await;

    assert!(!any(&inputs, is_cert1), "the certificate alone is taken");
    assert_eq!(harness.storage().state_cert_cloned().await, None);
    let slot = harness.current_view().max(id.view);
    let received = received_before_marker(&harness, peer, slot).await;
    assert!(
        received.iter().any(|m| matches!(
            m.message_type,
            MessageType::CertificateFetch(CertificateFetchMessage::Request(asked)) if asked == id
        )),
        "setup: the node asked for the certificate; received: {received:#?}"
    );
}

/// Give a node `answer` unasked, then a hint for it and `answer` again, and
/// check that only the second reaches consensus, as an input `accepted`
/// matches, and that the node asked the announcer once under its own key.
/// Returns the node.
async fn asked_for_and_only_then_accepted(
    answer: FetchedCertificate<TestTypes>,
    accepted: fn(&ConsensusInput<TestTypes>) -> bool,
) -> TestHarness {
    let id = answer.id();
    let node_key = key_pair(0).0;
    let mut harness = TestHarness::new(0).await;
    let peer = LatePeer::node(1);
    harness.add_peer(peer.key, peer.info.clone());
    let sender = peer.key;
    let from_peer = move |fetch| Message::<TestTypes, Validated> {
        sender,
        message_type: MessageType::CertificateFetch(fetch),
    };
    let answer = CertificateFetchMessage::Response(answer);

    harness.message(from_peer(answer.clone()));
    let unasked = harness.process_for(Duration::from_millis(500)).await;
    assert!(!any(&unasked, accepted), "an unasked answer is taken");

    harness.message(from_peer(CertificateFetchMessage::Hint(id)));
    harness.process_for(2 * FETCH_GRACE).await;
    harness.message(from_peer(answer));
    harness.process_until(|inputs| any(inputs, accepted)).await;

    let slot = harness.current_view().max(id.view);
    let received = received_before_marker(&harness, peer, slot).await;
    let requests: Vec<_> = received
        .iter()
        .filter_map(|m| match &m.message_type {
            MessageType::CertificateFetch(CertificateFetchMessage::Request(id)) => {
                Some((m.sender, *id))
            },
            _ => None,
        })
        .collect();
    assert_eq!(requests, [(node_key, id)], "received: {received:#?}");
    harness
}

/// A node that has entered epoch 2 answers a timeout vote that still names
/// epoch 1 with the epoch change that ends epoch 1, sent under its own key.
#[tokio::test(flavor = "multi_thread")]
async fn epoch_change_sent_to_a_lagging_voter_names_the_node_as_sender() {
    const EPOCH_HEIGHT: u64 = 10;
    let test_data = TestData::new_with_epoch_height(11, EPOCH_HEIGHT).await;
    let node_key = key_pair(0).0;
    let first = EpochNumber::genesis();
    let second = first + 1;
    let mut harness = TestHarness::new(0).await;
    for view in &test_data.views[..10] {
        certify(&mut harness, view, &node_key).await;
    }
    let boundary = &test_data.views[9];
    harness.apply_and_process(ConsensusInput::EpochChange(EpochChangeMessage::validated(
        boundary.cert1.clone(),
        boundary.cert2.clone(),
        boundary.proposal.data.clone(),
    )));
    assert!(
        any(
            harness.outputs(),
            |o| matches!(o, ConsensusOutput::ViewChanged(_, e) if *e == second)
        ),
        "setup: the node enters epoch 2"
    );
    let voter = LatePeer::node(2);
    harness.add_peer(voter.key, voter.info.clone());

    harness.message(test_data.views[10].timeout_vote3_input_for_epoch(2, first, None));

    let slot = harness.current_view();
    let received = received_before_marker(&harness, voter, slot).await;
    let changes: Vec<_> = received
        .iter()
        .filter_map(|m| match &m.message_type {
            MessageType::Consensus(ConsensusMessage::EpochChange(change)) => {
                Some((m.sender, change.cert1.data.epoch))
            },
            _ => None,
        })
        .collect();
    assert!(
        !changes.is_empty(),
        "the voter gets an epoch change; received: {received:#?}"
    );
    for (sender, epoch) in changes {
        assert_eq!(sender, node_key, "the epoch change is sent by the node");
        assert_eq!(epoch, Some(first), "the epoch change ends epoch 1");
    }
}

/// A node counts its own VID share, which it holds once the proposal pairs
/// with it, towards rebuilding the block: with it, one share less than the
/// recovery threshold from the other nodes is enough. The node's broadcast of
/// its own share never comes back to it here, so the share it holds is the
/// only copy it has.
#[tokio::test]
async fn own_share_counts_towards_reconstructing_the_block() {
    let test_data = TestData::new(1).await;
    let view = &test_data.views[0];
    let node_key = key_pair(0).0;
    assert_ne!(
        view.leader_public_key, node_key,
        "setup: the node does not lead the view, so it does not build the block"
    );
    let recovery_threshold = view.vid_shares[0].common.param.recovery_threshold as u64;
    let mut harness = TestHarness::new(0).await;
    // No public route keeps a node's own broadcast from coming back to it, so
    // this test drops it on the node's network.
    harness
        .coordinator_mut()
        .network_mut()
        .drop_inbound(Box::new(move |message| {
            matches!(
                &message.message_type,
                MessageType::Consensus(ConsensusMessage::VidShareBroadcast(share))
                    if share.recipient_key == node_key
            )
        }));

    for fragment in view.vid_share_inputs(&node_key) {
        harness.message(fragment);
    }
    harness.message(view.proposal_input());
    for i in 1..recovery_threshold {
        harness.message(view.vid_share_broadcast_input(i));
    }

    timeout(
        Duration::from_secs(20),
        harness.process_until(|inputs| any(inputs, is_block_reconstructed)),
    )
    .await
    .expect("the node rebuilds the block with its own share");
}

/// A node that fetches a missing payload asks other nodes, under its own key,
/// and never itself: over ten requests, the nine other members of the stake
/// table and then a new round.
#[tokio::test(flavor = "multi_thread")]
async fn payload_requests_go_to_peers_and_never_to_the_node_itself() {
    let test_data = TestData::new(1).await;
    let view = &test_data.views[0];
    let node_key = key_pair(0).0;
    let mut harness = TestHarness::new(0).await;
    let peer = LatePeer::node(1);
    harness.add_peer(peer.key, peer.info.clone());
    // A request the node sends itself comes back to it. No public route shows
    // where a node sends a request, so this test counts them on its network.
    let asked_itself = Arc::new(AtomicUsize::new(0));
    {
        let asked_itself = Arc::clone(&asked_itself);
        harness
            .coordinator_mut()
            .network_mut()
            .drop_inbound(Box::new(move |message| {
                let own_request = message.sender == node_key
                    && matches!(
                        message.message_type,
                        MessageType::PayloadFetch(PayloadFetchMessage::Req(_))
                    );
                if own_request {
                    asked_itself.fetch_add(1, Ordering::SeqCst);
                }
                own_request
            }));
    }
    for fragment in view.vid_share_inputs(&node_key) {
        harness.message(fragment);
    }
    harness.message(view.proposal_input());
    harness
        .process_until_output(|outputs| any(outputs, is_proposal_paired))
        .await;

    for _ in 0..10 {
        harness
            .coordinator_mut()
            .process_consensus_output(ConsensusOutput::RequestMissingPayload {
                view: view.view_number,
                payload_commitment: view.vid_commitment(),
            })
            .unwrap();
    }
    // Long enough for a request the node sent itself to come back.
    harness.process_for(Duration::from_secs(1)).await;

    assert_eq!(
        asked_itself.load(Ordering::SeqCst),
        0,
        "the node asks itself for the payload"
    );
    let slot = harness.current_view().max(view.view_number);
    let received = received_before_marker(&harness, peer, slot).await;
    let requests: Vec<_> = received
        .iter()
        .filter(|m| {
            matches!(
                m.message_type,
                MessageType::PayloadFetch(PayloadFetchMessage::Req(_))
            )
        })
        .collect();
    assert!(
        !requests.is_empty(),
        "the peer is asked for the payload; received: {received:#?}"
    );
    for request in requests {
        assert_eq!(request.sender, node_key, "the request is sent by the node");
    }
}

/// A node outside the stake table of its epoch sends no timeout vote when its
/// view times out. A member in the same place does.
#[tokio::test]
async fn a_node_outside_the_stake_table_sends_no_timeout_vote() {
    let view = ViewNumber::new(2);
    let epoch = EpochNumber::genesis() + 1;
    let lock = || UpgradeLock::<TestTypes>::new(Upgrade::trivial(NEW_PROTOCOL_VERSION));
    let timeout_votes = |harness: &ConsensusHarness| {
        harness
            .outputs()
            .iter()
            .filter(|o| matches!(o, ConsensusOutput::SendTimeoutVote(..)))
            .count()
    };

    let mut member = ConsensusHarness::new_with_upgrade_lock(0, 10, lock()).await;
    member.set_view(view, epoch);
    member.apply(ConsensusInput::Timeout(view)).await;
    assert!(timeout_votes(&member) > 0, "setup: a member votes");

    let mut outsider = ConsensusHarness::new_with_upgrade_lock(OUTSIDER, 10, lock()).await;
    outsider.set_view(view, epoch);
    outsider.apply(ConsensusInput::Timeout(view)).await;

    assert_eq!(timeout_votes(&outsider), 0, "the outsider votes");
}

// Helpers.

/// Give `harness` the proposal, the votes and the shares of `view` until it
/// holds both certificates of the view.
async fn certify(harness: &mut TestHarness, view: &TestView, node_key: &BLSPubKey) {
    for fragment in view.vid_share_inputs(node_key) {
        harness.message(fragment);
    }
    harness.message(view.proposal_input());
    for i in 0..THRESHOLD {
        harness.message(view.vote1_input(i));
        harness.message(view.vid_share_broadcast_input(i));
    }
    harness
        .process_until(|inputs| {
            any(inputs, is_cert1)
                && any(inputs, is_block_reconstructed)
                && any(inputs, is_state_validated)
        })
        .await;
    for i in 0..THRESHOLD {
        harness.message(view.vote2_input(i));
    }
    harness.process_until(|inputs| any(inputs, is_cert2)).await;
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

/// Broadcast a marker from `harness` at `slot`, start `peer`, and return what
/// the peer receives before the marker: every message still queued for it at
/// a lower slot, and those sent to it earlier at `slot`.
///
/// The network rejects a message whose sender is not the harness node, so a
/// message the node sends under another key fails the test here.
async fn received_before_marker(
    harness: &TestHarness,
    peer: LatePeer,
    slot: ViewNumber,
) -> Vec<Message<TestTypes, Unchecked>> {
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

    let mut network = peer.start(harness_node).await;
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
            return received;
        }
        received.push(message);
    }
}
