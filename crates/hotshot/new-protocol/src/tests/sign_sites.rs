//! The signatures of what this node signs: its messages and its storage
//! records.
//!
//! Each test drives a component through its normal inputs and checks that
//! what it sends or stores carries the signature the node's own key makes over
//! the data, byte for byte. BLS signing is deterministic, so a change to how
//! the node signs must leave these bytes as they are.

use std::{
    collections::BTreeMap,
    net::Ipv4Addr,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use committable::{Commitment, Committable};
use hotshot_example_types::{
    node_types::TestTypes, state_types::TestInstanceState, storage_types::TestStorage,
};
use hotshot_metrics::NoMetrics;
use hotshot_types::{
    PeerConnectInfo,
    addr::NetAddr,
    consensus::ConsensusMetricsValue,
    consensus_signature::ConsensusPrivKey,
    data::{
        DaProposal2, EpochNumber, Leaf2, QuorumProposalWrapper, VidCommitment, VidDisperseShare,
        ViewNumber,
    },
    drb::{DrbInput, DrbResult},
    event::HotShotAction,
    initializer::HotShotInitializer,
    light_client::StateKeyPair,
    message::{Proposal as SignedProposal, UpgradeLock},
    signature_key::BLSPubKey,
    signer::Signer,
    simple_certificate::{LightClientStateUpdateCertificateV2, UpgradeCertificate},
    simple_vote::{LockView, VersionedVoteData, Voteable},
    traits::{
        node_implementation::NodeType,
        signature_key::{SchemeId, SignatureKey},
        storage::Storage as StorageTrait,
    },
    upgrade_config::UpgradeConfig,
    vote::HasViewNumber,
    x25519::Keypair,
};
use tokio::{
    sync::mpsc,
    time::{sleep, timeout},
};
use versions::{NEW_PROTOCOL_VERSION, Upgrade, version};

use super::common::{
    assertions::node_index_for_key,
    coordinator_builder::build_genesis_cert1,
    harness::TestHarness,
    runner::TestRunner,
    utils::{ConsensusHarness, MockBlock, TestData, key_map_with_num_nodes},
};
use crate::{
    consensus::{ConsensusInput, ConsensusOutput},
    coordinator::{Coordinator, restored::Restored},
    helpers::{proposal_commitment, test_timeout_epoch_lock, test_upgrade_lock},
    message::{
        Certificate1, ConsensusMessage, Message, MessageType, ProposalFetchMessage, TimeoutVote,
        Unchecked,
    },
    network::Cliquenet,
    storage::{ConsensusStorage, NewProtocolStorage, Storage, StorageOutput},
    tests::common::signing::test_signer,
};

type Signature = <BLSPubKey as SignatureKey>::PureAssembledSignatureType;

/// A signed DA proposal, as storage records it.
type DaRecord = SignedProposal<TestTypes, DaProposal2<TestTypes>>;

/// The key pair of the test node with index `i`.
fn key_pair(i: u64) -> (BLSPubKey, ConsensusPrivKey) {
    BLSPubKey::generated_from_seed_indexed([0; 32], i)
}

/// The signature `private_key` makes over `data`.
fn signature(private_key: &ConsensusPrivKey, data: &[u8]) -> Signature {
    BLSPubKey::sign(private_key, data, SchemeId::Bls).expect("the key signs")
}

/// The signature `private_key` makes over a vote for `data` at `view`.
fn vote_signature<D: Voteable<TestTypes>>(
    private_key: &ConsensusPrivKey,
    data: &D,
    view: ViewNumber,
    lock: &UpgradeLock<TestTypes>,
) -> Signature {
    let commit = VersionedVoteData::new_infallible(data.clone(), view, lock).commit();
    signature(private_key, commit.as_ref())
}

fn leaf_commit_bytes(proposal: &crate::message::Proposal<TestTypes>) -> Vec<u8> {
    let leaf: Leaf2<TestTypes> = proposal.clone().into();
    commitment_bytes(leaf.commit())
}

/// The bytes of `commitment`, as a signature covers them.
fn commitment_bytes<C: Committable>(commitment: Commitment<C>) -> Vec<u8> {
    let bytes: &[u8] = commitment.as_ref();
    bytes.to_vec()
}

// Consensus: proposal, votes, timeout votes and the re-vote request.

/// The leader signs its proposal over the proposal's leaf, and persists it
/// with the signature it sends.
#[tokio::test]
async fn proposal_is_signed_by_the_leader_over_its_leaf() {
    let test_data = TestData::new(4).await;
    let leader_key = test_data.views[1].leader_public_key;
    let leader = node_index_for_key(&leader_key);
    let (_, leader_private_key) = key_pair(leader);
    let mut harness = ConsensusHarness::new(leader).await;

    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&leader_key))
        .await;
    harness.apply(test_data.views[0].cert1_input()).await;

    let view = test_data.views[1].view_number;
    let sent = harness
        .outputs()
        .iter()
        .find_map(|o| match o {
            ConsensusOutput::SendProposal(p) if p.data.view_number == view => Some(p.clone()),
            _ => None,
        })
        .expect("the leader sends its proposal");
    let persisted = harness
        .outputs()
        .iter()
        .find_map(|o| match o {
            ConsensusOutput::PersistProposal(p) if p.data.view_number == view => Some(p.clone()),
            _ => None,
        })
        .expect("the leader persists its proposal");

    let leaf = leaf_commit_bytes(&sent.data);
    let expected = signature(&leader_private_key, &leaf);
    assert_eq!(
        sent.signature, expected,
        "the leader's signature of the leaf"
    );
    assert!(leader_key.validate(&sent.signature, &leaf));
    assert_eq!(persisted.data, sent.data);
    assert_eq!(
        persisted.signature, expected,
        "persisted with the signature it is sent with"
    );
}

/// A node signs its vote1 with its own key, over the vote data of the
/// proposal's leaf.
#[tokio::test]
async fn vote1_is_signed_with_the_node_key() {
    let (node_key, node_private_key) = key_pair(0);
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(2).await;
    let voted = &test_data.views[0];

    harness
        .apply_pair(voted.proposal_input_consensus(&node_key))
        .await;

    let vote = harness
        .outputs()
        .iter()
        .find_map(|o| match o {
            ConsensusOutput::SendVote1(v) if v.vote.view_number() == voted.view_number => {
                Some(v.vote.clone())
            },
            _ => None,
        })
        .expect("the node votes1");
    assert_eq!(vote.signature.0, node_key);
    assert_eq!(
        vote.data.leaf_commit,
        proposal_commitment(&voted.proposal.data)
    );
    assert_eq!(
        vote.signature.1,
        vote_signature(
            &node_private_key,
            &vote.data,
            vote.view_number,
            &test_upgrade_lock()
        )
    );
}

/// A node signs its vote2 with its own key, over the vote data of the
/// certified leaf.
#[tokio::test]
async fn vote2_is_signed_with_the_node_key() {
    let (node_key, node_private_key) = key_pair(0);
    let mut harness = ConsensusHarness::new(0).await;
    let test_data = TestData::new(3).await;

    for v in &test_data.views[..2] {
        harness
            .apply_pair(v.proposal_input_consensus(&node_key))
            .await;
        harness.apply(v.block_reconstructed_input()).await;
    }
    let certified = &test_data.views[1];
    harness.apply(certified.cert1_input()).await;

    let vote = harness
        .outputs()
        .iter()
        .find_map(|o| match o {
            ConsensusOutput::SendVote2(v) if v.view_number() == certified.view_number => {
                Some(v.clone())
            },
            _ => None,
        })
        .expect("the node votes2");
    assert_eq!(vote.signature.0, node_key);
    assert_eq!(
        vote.data.leaf_commit,
        proposal_commitment(&certified.proposal.data)
    );
    assert_eq!(
        vote.signature.1,
        vote_signature(
            &node_private_key,
            &vote.data,
            vote.view_number,
            &test_upgrade_lock()
        )
    );
}

/// Before the timeout epoch version, a node signs its timeout vote with its
/// own key, over the view and its epoch.
#[tokio::test]
async fn timeout_vote_is_signed_with_the_node_key() {
    let (node_key, node_private_key) = key_pair(0);
    let lock = UpgradeLock::<TestTypes>::new(Upgrade::trivial(NEW_PROTOCOL_VERSION));
    let mut harness = ConsensusHarness::new_with_upgrade_lock(0, 10, lock.clone()).await;
    let view = ViewNumber::new(2);
    let epoch = EpochNumber::genesis() + 1;
    harness.set_view(view, epoch);

    harness.apply(ConsensusInput::Timeout(view)).await;

    let votes: Vec<_> = harness
        .outputs()
        .iter()
        .filter_map(|o| match o {
            ConsensusOutput::SendTimeoutVote(vote, ..) => Some(vote.clone()),
            _ => None,
        })
        .collect();
    let [TimeoutVote::V2(vote)] = votes.as_slice() else {
        panic!("expected one timeout vote of 0.6, got {votes:?}");
    };
    assert_eq!(vote.signature.0, node_key);
    assert_eq!(vote.data.view, view);
    assert_eq!(vote.data.epoch, Some(epoch));
    assert_eq!(
        vote.signature.1,
        vote_signature(&node_private_key, &vote.data, vote.view_number, &lock)
    );
}

/// Under the timeout epoch version, a node signs its timeout vote with its
/// own key, over the view, its epoch and the lock it holds.
#[tokio::test]
async fn timeout_vote_naming_a_lock_is_signed_with_the_node_key() {
    let (node_key, node_private_key) = key_pair(0);
    let lock = test_timeout_epoch_lock::<TestTypes>();
    let mut harness = ConsensusHarness::new_with_upgrade_lock(0, 10, lock.clone()).await;
    let test_data = TestData::new(2).await;
    let locked = &test_data.views[0];
    harness
        .apply_pair(locked.proposal_input_consensus(&node_key))
        .await;
    harness.apply(locked.block_reconstructed_input()).await;
    harness.apply(locked.cert1_input()).await;
    assert_eq!(
        harness.consensus.lock_view().map(|lock| lock.view),
        Some(locked.view_number),
        "setup: the node is locked"
    );

    let view = harness.consensus.current_view();
    harness.apply(ConsensusInput::Timeout(view)).await;

    let votes: Vec<_> = harness
        .outputs()
        .iter()
        .filter_map(|o| match o {
            ConsensusOutput::SendTimeoutVote(vote, ..) => Some(vote.clone()),
            _ => None,
        })
        .collect();
    let [TimeoutVote::V3(ballot)] = votes.as_slice() else {
        panic!("expected one lock-carrying timeout vote, got {votes:?}");
    };
    let vote = ballot.vote();
    assert_eq!(vote.signature.0, node_key);
    assert_eq!(vote.data.view, view);
    assert_eq!(vote.data.lock, Some(LockView::of(&locked.cert1)));
    assert_eq!(
        vote.signature.1,
        vote_signature(&node_private_key, &vote.data, vote.view_number, &lock)
    );
}

/// The last block of epoch 1 is at view 10.
const EPOCH_HEIGHT: u64 = 10;
/// Index into `TestData::views` of view 10.
const BOUNDARY: usize = 9;

/// The index of the test key that leads `view` in `epoch`.
fn leader_index(harness: &ConsensusHarness, view: ViewNumber, epoch: EpochNumber) -> u64 {
    let leader = harness
        .consensus
        .leader_of(view, epoch)
        .expect("the view has a leader");
    node_index_for_key(&leader)
}

/// A node, run under the certificate rule, through views 1..=9 of epoch 1,
/// with the boundary block at view 10 proposed, voted on and paired with its
/// payload, and then the boundary block's `Certificate1`.
async fn node_with_the_boundary_certificate(
    node_index: u64,
    test_data: &TestData,
) -> ConsensusHarness {
    let node_key = key_pair(node_index).0;
    let mut harness = ConsensusHarness::new_with_upgrade_lock(
        node_index,
        EPOCH_HEIGHT,
        test_timeout_epoch_lock(),
    )
    .await;
    for v in &test_data.views[..BOUNDARY] {
        harness
            .apply_pair(v.proposal_input_consensus(&node_key))
            .await;
        harness.apply(v.block_reconstructed_input()).await;
        harness.apply(v.cert1_input()).await;
        harness.apply(v.cert2_input()).await;
    }
    let boundary = &test_data.views[BOUNDARY];
    harness
        .apply_pair(boundary.proposal_input_consensus(&node_key))
        .await;
    harness.apply(boundary.block_reconstructed_input()).await;
    harness.apply(boundary.cert1_input()).await;
    harness
}

/// The leader of the view after the boundary block signs its re-vote request
/// over the re-vote, and a node that receives the request signs its vote1 on
/// it with its own key, over the boundary block's vote data.
#[tokio::test]
async fn revote_request_and_its_vote1_are_signed_with_the_senders_keys() {
    let test_data = TestData::new_with_epoch_height(BOUNDARY + 1, EPOCH_HEIGHT).await;
    let boundary = &test_data.views[BOUNDARY];
    let revote_view = ViewNumber::new(11);
    let epoch = EpochNumber::new(1);
    let probe =
        ConsensusHarness::new_with_upgrade_lock(0, EPOCH_HEIGHT, test_timeout_epoch_lock()).await;
    let leader = leader_index(&probe, revote_view, epoch);
    let (leader_key, leader_private_key) = key_pair(leader);

    let leader_node = node_with_the_boundary_certificate(leader, &test_data).await;
    let request = leader_node
        .outputs()
        .iter()
        .find_map(|o| match o {
            ConsensusOutput::SendReVote(request) => Some(request.clone()),
            _ => None,
        })
        .expect("the leader sends a re-vote request");
    assert_eq!(request.revote.view, revote_view);
    assert_eq!(
        request.signature,
        signature(&leader_private_key, request.revote.commit().as_ref()),
        "the leader's signature of the re-vote"
    );
    assert!(request.signed_by(&leader_key));

    let voter = if leader == 0 { 1 } else { 0 };
    let (voter_key, voter_private_key) = key_pair(voter);
    let mut voter_node = node_with_the_boundary_certificate(voter, &test_data).await;
    voter_node.apply(ConsensusInput::ReVote(request)).await;

    let vote = voter_node
        .outputs()
        .iter()
        .find_map(|o| match o {
            ConsensusOutput::SendVote1(v) if v.vote.view_number() == revote_view => {
                Some(v.vote.clone())
            },
            _ => None,
        })
        .expect("the node votes1 on the re-vote");
    assert_eq!(vote.signature.0, voter_key);
    assert_eq!(vote.data, boundary.cert1.data);
    assert_eq!(
        vote.signature.1,
        vote_signature(
            &voter_private_key,
            &vote.data,
            revote_view,
            &test_timeout_epoch_lock()
        )
    );
}

// Coordinator: proposal fetch requests and VID share fragments.

/// A node that fetches a missing proposal signs its request with its own key,
/// over the request's view and key.
#[tokio::test(flavor = "multi_thread")]
async fn proposal_fetch_request_is_signed_with_the_node_key() {
    let (node_key, node_private_key) = key_pair(0);
    let test_data = TestData::new(3).await;
    let missing = &test_data.views[2];
    let (view, epoch) = (missing.view_number, missing.epoch_number);
    let mut harness = TestHarness::new(0).await;
    let peer = LatePeer::new();
    harness.add_peer(peer.key, peer.info.clone());

    let coordinator = harness.coordinator_mut();
    coordinator
        .process_consensus_output(ConsensusOutput::RequestMissingProposal {
            view,
            leaf_commit: missing.leaf.commit(),
        })
        .unwrap();
    coordinator
        .process_consensus_output(ConsensusOutput::ViewChanged(view, epoch))
        .unwrap();

    let received = received_before_marker(&harness, peer, view).await;
    let requests: Vec<_> = received
        .iter()
        .filter_map(|m| match &m.message_type {
            MessageType::ProposalFetch(ProposalFetchMessage::Request(request)) => {
                Some((m.sender, request.clone()))
            },
            _ => None,
        })
        .collect();
    assert!(!requests.is_empty(), "the node sends a fetch request");
    for (sender, request) in requests {
        assert_eq!(sender, node_key);
        assert_eq!(request.payload.key, node_key);
        assert_eq!(request.payload.view_number, view);
        assert_eq!(
            request.signature,
            signature(&node_private_key, request.payload.commit().as_ref())
        );
        assert!(request.validate_sender(&node_key));
    }
}

/// A leader that disperses a block signs every VID share fragment with its own
/// key, over the payload commitment.
#[tokio::test(flavor = "multi_thread")]
async fn vid_share_fragments_are_signed_with_the_leader_key() {
    let (node_key, node_private_key) = key_pair(0);
    let recipient = key_pair(1).0;
    let mut harness = TestHarness::new(0).await;
    let peer = LatePeer::member(1);
    harness.add_peer(peer.key, peer.info.clone());
    let view = ViewNumber::new(1);
    let epoch = EpochNumber::genesis();
    let block = MockBlock::for_epoch(harness.membership(), epoch);

    harness
        .coordinator_mut()
        .process_consensus_output(ConsensusOutput::RequestVidDisperse {
            view,
            epoch,
            payload: block.block.clone(),
            metadata: block.metadata,
            payload_commitment: block.payload_commitment,
        })
        .unwrap();
    drive_until(
        &mut harness,
        |input| matches!(input, ConsensusInput::VidDisperseCreated(v, _) if *v == view),
    )
    .await;

    let received = received_before_marker(&harness, peer, view).await;
    let fragments: Vec<_> = received
        .iter()
        .filter_map(|m| match &m.message_type {
            MessageType::Consensus(ConsensusMessage::VidShareFragment(fragment)) => {
                Some((m.sender, fragment.clone()))
            },
            _ => None,
        })
        .collect();
    assert!(!fragments.is_empty(), "the recipient gets its fragments");
    let expected = signature(&node_private_key, block.payload_commitment.as_ref());
    for (sender, fragment) in fragments {
        assert_eq!(sender, node_key);
        assert_eq!(fragment.data.recipient_key, recipient);
        assert_eq!(fragment.data.payload_commitment, block.payload_commitment);
        assert_eq!(fragment.signature, expected);
    }
}

// Storage: the records of VID shares and DA proposals.

/// The storage record of a VID share is signed with the node's own key, over
/// the share's payload commitment.
#[tokio::test]
async fn stored_vid_share_is_signed_with_the_node_key() {
    let (node_key, node_private_key) = key_pair(0);
    let test_data = TestData::new(1).await;
    let share = test_data.views[0].vid_share_for(&node_key);
    let view = share.view_number;
    let inner = TestStorage::<TestTypes>::default();
    let mut storage = Storage::new(inner.clone(), test_signer(&node_private_key));

    storage.append_vid(share.clone());

    assert_eq!(storage.next().await.unwrap(), StorageOutput::Vid(view));
    let stored = inner
        .vids_cloned()
        .await
        .get(&view)
        .and_then(|shares| shares.get(&node_key).cloned())
        .expect("the share is stored");
    assert_eq!(stored.data, VidDisperseShare::V2(share.clone()));
    assert_eq!(
        stored.signature,
        signature(&node_private_key, share.payload_commitment.as_ref())
    );
}

/// The storage record of a DA proposal is signed with the node's own key, over
/// empty data.
#[tokio::test]
async fn stored_da_proposal_is_signed_with_the_node_key() {
    let (_, node_private_key) = key_pair(0);
    let recorder = DaRecorder::default();
    let mut storage = Storage::new(recorder.clone(), test_signer(&node_private_key));
    let block = MockBlock::new();
    let view = ViewNumber::new(4);
    let epoch = EpochNumber::genesis();

    storage.append_da(
        view,
        epoch,
        block.block.clone(),
        block.metadata,
        VidCommitment::V2(block.payload_commitment),
    );
    storage.flush().await;

    let stored = recorder.da_at(view).expect("the DA proposal is stored");
    assert_eq!(stored.data.view_number, view);
    assert_eq!(stored.data.epoch, Some(epoch));
    assert_eq!(stored.signature, signature(&node_private_key, &[]));
}

/// A coordinator made from genesis stores the genesis DA proposal when it
/// starts, signed with the node's own key over empty data.
#[tokio::test(flavor = "multi_thread")]
async fn genesis_da_proposal_is_stored_signed_with_the_node_key() {
    let epoch_height = 10;
    let (public_key, private_key) = key_pair(0);
    let state_key_pair = StateKeyPair::generate_from_seed_indexed([0; 32], 0);
    let upgrade_lock = test_upgrade_lock::<TestTypes>();
    let (membership, _storage, _client) =
        super::common::utils::mock_membership_with_num_nodes(10, epoch_height, public_key);
    let initializer = HotShotInitializer::from_genesis(
        TestInstanceState::default(),
        epoch_height,
        vec![],
        Upgrade::trivial(NEW_PROTOCOL_VERSION),
    )
    .await
    .unwrap();
    let network = Cliquenet::create(
        "test-genesis-da",
        public_key,
        Keypair::derive_from::<BLSPubKey>(&private_key).unwrap(),
        NetAddr::Inet(
            Ipv4Addr::LOCALHOST.into(),
            test_utils::reserve_tcp_port().unwrap(),
        ),
        vec![],
        None,
        upgrade_lock.clone(),
        Box::new(NoMetrics),
    )
    .await
    .unwrap();
    let recorder = DaRecorder::default();

    let signer = Signer::new(private_key.clone(), membership.clone());
    let restored = Restored::from_initializer(&initializer, &membership, None, None, None);
    let mut coordinator = Coordinator::maker()
        .membership_coordinator(membership)
        .network(network)
        .initializer(&initializer)
        .upgrade_lock(upgrade_lock)
        .signer(signer.clone())
        .state_private_key(state_key_pair.sign_key_ref().clone())
        .stake_table_capacity(10)
        .timeout_duration(Duration::from_secs(30))
        .empty_block_delay(Duration::from_secs(1))
        .block_sizes(BTreeMap::new())
        .storage(Storage::new(recorder.clone(), signer))
        .restored(restored)
        .metrics(&NoMetrics)
        .consensus_metrics(ConsensusMetricsValue::new(&NoMetrics))
        .upgrade_config(UpgradeConfig::default())
        .external_tx(mpsc::unbounded_channel().0)
        .make();
    coordinator.start();

    let genesis = ViewNumber::genesis();
    let stored = timeout(Duration::from_secs(10), async {
        loop {
            if let Some(stored) = recorder.da_at(genesis) {
                return stored;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the genesis DA proposal is stored");
    assert_eq!(stored.data.epoch, Some(EpochNumber::genesis()));
    assert_eq!(stored.signature, signature(&private_key, &[]));
}

// The network: every signed message of an upgrade run.

/// Proposing open for views [start, stop); voting and times unrestricted.
fn upgrade_window(start: u64, stop: u64) -> UpgradeConfig {
    UpgradeConfig {
        start_proposing_view: start,
        stop_proposing_view: stop,
        start_voting_view: 0,
        stop_voting_view: u64::MAX,
        start_proposing_time: 0,
        stop_proposing_time: u64::MAX,
        start_voting_time: 0,
        stop_voting_time: u64::MAX,
    }
}

/// In a network that proposes and votes on an upgrade, every signed message a
/// node receives carries the signature its sender's key makes over the
/// message's data: proposals, votes, VID share fragments, the upgrade
/// proposal and the upgrade votes, and any timeout vote, re-vote request or
/// proposal fetch request on the way.
#[tokio::test(flavor = "multi_thread")]
async fn messages_on_the_wire_carry_their_senders_signatures() {
    const NUM_NODES: usize = 5;
    let upgrade = Upgrade::new(NEW_PROTOCOL_VERSION, version(0, 7));
    let checker = Arc::new(WireSignatures::new(NUM_NODES, UpgradeLock::new(upgrade)));
    let hook = {
        let checker = Arc::clone(&checker);
        Arc::new(
            move |_node: usize, message: &Message<TestTypes, Unchecked>| {
                checker.check(message);
                false
            },
        )
    };
    let mut runner = TestRunner::builder()
        .num_nodes(NUM_NODES)
        .epoch_height(10)
        .target_decisions(15)
        .upgrade(upgrade)
        .upgrade_config(upgrade_window(5, 15))
        .drop_inbound(hook)
        .build();
    runner.run().await.unwrap();

    let (checked, wrong) = checker.results();
    assert!(
        wrong.is_empty(),
        "messages with a wrong signature: {wrong:#?}"
    );
    for kind in [
        "proposal",
        "vote1",
        "vote2",
        "vid share fragment",
        "upgrade proposal",
        "upgrade vote",
    ] {
        assert!(
            checked.get(kind).is_some_and(|n| *n > 0),
            "no {kind} was checked; checked: {checked:?}"
        );
    }
}

/// Checks each signed message against the signature the sender's test key
/// makes over the message's data.
struct WireSignatures {
    keys: BTreeMap<BLSPubKey, ConsensusPrivKey>,
    lock: UpgradeLock<TestTypes>,
    checked: Mutex<BTreeMap<&'static str, usize>>,
    wrong: Mutex<Vec<String>>,
}

impl WireSignatures {
    fn new(num_nodes: usize, lock: UpgradeLock<TestTypes>) -> Self {
        Self {
            keys: key_map_with_num_nodes(num_nodes as u64),
            lock,
            checked: Mutex::new(BTreeMap::new()),
            wrong: Mutex::new(Vec::new()),
        }
    }

    fn check(&self, message: &Message<TestTypes, Unchecked>) {
        let Some((kind, signer, sent, data)) = self.signed_part(message) else {
            return;
        };
        let expected = self
            .keys
            .get(&signer)
            .map(|private_key| signature(private_key, &data));
        let view = message.view_number();
        if signer != message.sender {
            self.wrong.lock().unwrap().push(format!(
                "{kind} at view {view}: signed by {signer}, sent by {}",
                message.sender
            ));
        } else if expected.as_ref() != Some(&sent) {
            self.wrong
                .lock()
                .unwrap()
                .push(format!("{kind} at view {view} from {signer}"));
        }
        *self.checked.lock().unwrap().entry(kind).or_default() += 1;
    }

    fn results(&self) -> (BTreeMap<&'static str, usize>, Vec<String>) {
        (
            self.checked.lock().unwrap().clone(),
            self.wrong.lock().unwrap().clone(),
        )
    }

    /// The kind of `message`, its signer, its signature and the data signed.
    fn signed_part(
        &self,
        message: &Message<TestTypes, Unchecked>,
    ) -> Option<(&'static str, BLSPubKey, Signature, Vec<u8>)> {
        let sender = message.sender;
        let consensus = match &message.message_type {
            MessageType::Consensus(consensus) => consensus,
            MessageType::ProposalFetch(ProposalFetchMessage::Request(request)) => {
                return Some((
                    "proposal fetch request",
                    request.payload.key,
                    request.signature.clone(),
                    commitment_bytes(request.payload.commit()),
                ));
            },
            _ => return None,
        };
        Some(match consensus {
            ConsensusMessage::Proposal(p) => (
                "proposal",
                sender,
                p.proposal.signature.clone(),
                leaf_commit_bytes(&p.proposal.data),
            ),
            ConsensusMessage::Vote1(v) => (
                "vote1",
                v.vote.signature.0,
                v.vote.signature.1.clone(),
                self.vote_data(&v.vote.data, v.vote.view_number),
            ),
            ConsensusMessage::Vote2(v) => (
                "vote2",
                v.signature.0,
                v.signature.1.clone(),
                self.vote_data(&v.data, v.view_number),
            ),
            ConsensusMessage::TimeoutVote(m) => (
                "timeout vote",
                m.vote.signature.0,
                m.vote.signature.1.clone(),
                self.vote_data(&m.vote.data, m.vote.view_number),
            ),
            ConsensusMessage::TimeoutVote3(m) => {
                let ballot = m.ballot().ok()?;
                let vote = ballot.vote();
                (
                    "lock-carrying timeout vote",
                    vote.signature.0,
                    vote.signature.1.clone(),
                    self.vote_data(&vote.data, vote.view_number),
                )
            },
            ConsensusMessage::ReVote(r) => (
                "re-vote request",
                sender,
                r.signature.clone(),
                commitment_bytes(r.revote.commit()),
            ),
            ConsensusMessage::VidShareFragment(f) => (
                "vid share fragment",
                sender,
                f.signature.clone(),
                AsRef::<[u8]>::as_ref(&f.data.payload_commitment).to_vec(),
            ),
            ConsensusMessage::UpgradeProposal(p) => (
                "upgrade proposal",
                sender,
                p.signature.clone(),
                commitment_bytes(p.data.upgrade_proposal.commit()),
            ),
            ConsensusMessage::UpgradeVote(v) => (
                "upgrade vote",
                v.signature.0,
                v.signature.1.clone(),
                self.vote_data(&v.data, v.view_number),
            ),
            _ => return None,
        })
    }

    /// The bytes a vote for `data` at `view` signs.
    fn vote_data<D: Voteable<TestTypes>>(&self, data: &D, view: ViewNumber) -> Vec<u8> {
        commitment_bytes(VersionedVoteData::new_infallible(data.clone(), view, &self.lock).commit())
    }
}

// Helpers.

/// Storage that records the DA proposals it is given, and keeps the rest in a
/// [`TestStorage`].
#[derive(Clone, Default)]
struct DaRecorder {
    inner: TestStorage<TestTypes>,
    das: Arc<Mutex<Vec<DaRecord>>>,
}

impl DaRecorder {
    /// The DA proposal stored for `view`, if any.
    fn da_at(&self, view: ViewNumber) -> Option<DaRecord> {
        self.das
            .lock()
            .unwrap()
            .iter()
            .find(|p| p.data.view_number == view)
            .cloned()
    }
}

#[async_trait]
impl StorageTrait<TestTypes> for DaRecorder {
    async fn append_vid(
        &self,
        proposal: &SignedProposal<TestTypes, VidDisperseShare<TestTypes>>,
    ) -> anyhow::Result<()> {
        StorageTrait::append_vid(&self.inner, proposal).await
    }

    async fn append_da2(
        &self,
        proposal: &DaRecord,
        vid_commit: VidCommitment,
    ) -> anyhow::Result<()> {
        self.das.lock().unwrap().push(proposal.clone());
        StorageTrait::append_da2(&self.inner, proposal, vid_commit).await
    }

    async fn append_proposal_wrapper(
        &self,
        proposal: &SignedProposal<TestTypes, QuorumProposalWrapper<TestTypes>>,
    ) -> anyhow::Result<()> {
        StorageTrait::append_proposal_wrapper(&self.inner, proposal).await
    }

    async fn record_action(&self, view: ViewNumber, action: HotShotAction) -> anyhow::Result<()> {
        StorageTrait::record_action(&self.inner, view, action).await
    }

    async fn update_state_cert(
        &self,
        state_cert: LightClientStateUpdateCertificateV2<TestTypes>,
    ) -> anyhow::Result<()> {
        StorageTrait::update_state_cert(&self.inner, state_cert).await
    }

    async fn update_decided_upgrade_certificate(
        &self,
        decided_upgrade_certificate: Option<UpgradeCertificate<TestTypes>>,
    ) -> anyhow::Result<()> {
        StorageTrait::update_decided_upgrade_certificate(&self.inner, decided_upgrade_certificate)
            .await
    }

    async fn store_drb_result(
        &self,
        epoch: EpochNumber,
        drb_result: DrbResult,
    ) -> anyhow::Result<()> {
        StorageTrait::store_drb_result(&self.inner, epoch, drb_result).await
    }

    async fn store_epoch_root(
        &self,
        epoch: EpochNumber,
        block_header: <TestTypes as NodeType>::BlockHeader,
    ) -> anyhow::Result<()> {
        StorageTrait::store_epoch_root(&self.inner, epoch, block_header).await
    }

    async fn load_drb_result(&self, epoch: EpochNumber) -> anyhow::Result<DrbResult> {
        StorageTrait::load_drb_result(&self.inner, epoch).await
    }

    async fn store_drb_input(&self, drb_input: DrbInput) -> anyhow::Result<()> {
        StorageTrait::store_drb_input(&self.inner, drb_input).await
    }

    async fn load_drb_input(&self, epoch: u64) -> anyhow::Result<DrbInput> {
        StorageTrait::load_drb_input(&self.inner, epoch).await
    }
}

#[async_trait]
impl NewProtocolStorage<TestTypes> for DaRecorder {
    async fn append_high_qc2(&self, high_qc: Certificate1<TestTypes>) -> anyhow::Result<()> {
        NewProtocolStorage::append_high_qc2(&self.inner, high_qc).await
    }

    async fn load_high_qc2(&self) -> anyhow::Result<Option<Certificate1<TestTypes>>> {
        NewProtocolStorage::load_high_qc2(&self.inner).await
    }

    async fn append_boundary_qc2(&self, qc: Certificate1<TestTypes>) -> anyhow::Result<()> {
        NewProtocolStorage::append_boundary_qc2(&self.inner, qc).await
    }

    async fn load_boundary_qc2(&self) -> anyhow::Result<Option<Certificate1<TestTypes>>> {
        NewProtocolStorage::load_boundary_qc2(&self.inner).await
    }
}

/// A peer that starts listening only when told to, so it receives what the
/// harness queued for it before then.
struct LatePeer {
    key: BLSPubKey,
    keypair: Keypair,
    info: PeerConnectInfo,
}

impl LatePeer {
    /// A peer outside the stake table.
    fn new() -> Self {
        Self::with_key(BLSPubKey::generated_from_seed_indexed([1; 32], 0))
    }

    /// The stake-table member with index `i`, at an address of its own, so
    /// that unicasts to the member reach it.
    fn member(i: u64) -> Self {
        Self::with_key(key_pair(i))
    }

    fn with_key((key, private_key): (BLSPubKey, ConsensusPrivKey)) -> Self {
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
async fn received_before_marker(
    harness: &TestHarness,
    peer: LatePeer,
    slot: ViewNumber,
) -> Vec<Message<TestTypes, Unchecked>> {
    let harness_node = harness.connect_info();
    // No message under test is a HighQc, which only catchup evidence sends.
    let genesis_cert1 = build_genesis_cert1(harness.coordinator().last_decided_leaf());
    let marker = Message {
        sender: harness_node.0,
        message_type: MessageType::Consensus(ConsensusMessage::HighQc(genesis_cert1)),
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
            message.message_type,
            MessageType::Consensus(ConsensusMessage::HighQc(_))
        ) {
            return received;
        }
        received.push(message);
    }
}

/// Drive the coordinator, without applying what it yields, until it yields an
/// input that `pred` matches.
async fn drive_until(harness: &mut TestHarness, pred: impl Fn(&ConsensusInput<TestTypes>) -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let next =
            tokio::time::timeout_at(deadline, harness.coordinator_mut().next_consensus_input());
        let input = next.await.expect("the input should arrive");
        if input.as_ref().is_ok_and(&pred) {
            return;
        }
    }
}
