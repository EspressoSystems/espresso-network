//! Proposal fetch requests and storage records of SLH-DSA epochs carry no
//! signature.
//!
//! An SLH-DSA signature is 17,088 bytes. In an epoch whose stake table names
//! its members by SLH-DSA keys, a proposal fetch request names the node's
//! SLH-DSA key and carries the placeholder signature: the transport
//! authenticates its source, and a node answers it only when that source holds
//! the request's key. The records a node stores for itself in such an epoch
//! carry the placeholder too. BLS epochs keep their signatures.

use std::{
    collections::BTreeSet,
    net::Ipv4Addr,
    num::NonZeroU64,
    sync::{Arc, Mutex},
    time::Duration,
};

use alloy::primitives::U256;
use async_trait::async_trait;
use committable::Committable;
use hotshot_example_types::{
    dual_key::{DualKeyMembership, dual_key_validator, switching_membership},
    membership::fetcher::ExternalMessage,
    node_types::TestTypesDualKey,
    storage_types::TestStorage,
};
use hotshot_metrics::NoMetrics;
use hotshot_types::{
    PeerConnectInfo, ValidatorConfig,
    addr::NetAddr,
    consensus_pub_key::ConsensusPubKey,
    consensus_signature::{ConsensusPrivKey, ConsensusSignature},
    data::{
        DaProposal2, EpochNumber, QuorumProposalWrapper, VidCommitment, VidDisperseShare,
        VidDisperseShare2, ViewNumber,
    },
    drb::{DrbInput, DrbResult, INITIAL_DRB_RESULT},
    epoch_membership::EpochMembershipCoordinator,
    event::HotShotAction,
    message::Proposal as SignedProposal,
    request_response::ProposalRequestPayload,
    signature_key::BLSPubKey,
    signer::Signer,
    simple_certificate::{LightClientStateUpdateCertificateV2, UpgradeCertificate},
    traits::{
        node_implementation::NodeType,
        signature_key::{SchemeId, SignatureKey},
        storage::Storage as StorageTrait,
    },
    upgrade_config::UpgradeConfig,
    x25519::Keypair,
};
use tokio::{sync::mpsc, time::timeout};

use super::common::{
    coordinator_builder::{UpgradeSetup, build_genesis_cert1, build_genesis_proposal},
    runner::{DropInbound, NetworkRunner},
    runner_types::{MembershipSetup, RunnerTypes},
    utils::{MockBlock, TestData},
};
use crate::{
    cert_fetch::FETCH_GRACE,
    coordinator::Coordinator,
    helpers::test_upgrade_lock,
    message::{
        Certificate1, Certificate2, ConsensusMessage, Message, MessageType, ProposalFetchMessage,
        ProposalFetchRequest, Unchecked,
    },
    network::{Cliquenet, Inbound, Role},
    storage::{NewProtocolStorage, Storage, StorageOutput},
    tests::common::coordinator_builder::build_test_coordinator,
};

type Validator = ValidatorConfig<TestTypesDualKey>;
type Request = ProposalFetchRequest<TestTypesDualKey>;
/// A signed DA proposal, as storage records it.
type DaRecord = SignedProposal<TestTypesDualKey, DaProposal2<TestTypesDualKey>>;

const SEED: [u8; 32] = [3; 32];
const VALIDATORS: u64 = 4;
const EPOCH_HEIGHT: u64 = 10;
const FIRST_EPOCH: EpochNumber = EpochNumber::new(1);
/// The first epoch whose stake table names its members by SLH-DSA keys.
const SWITCH_EPOCH: EpochNumber = EpochNumber::new(3);
/// The last epoch [`memberships`] holds a stake table for.
const LAST_EPOCH: EpochNumber = EpochNumber::new(5);
const VIEW: ViewNumber = ViewNumber::new(27);

// Making a request.

/// In an SLH-DSA epoch the request names the node's key for the epoch, its
/// SLH-DSA key, and carries the placeholder.
#[test]
fn request_in_an_slh_dsa_epoch_names_the_slh_dsa_key_and_carries_the_placeholder() {
    let validator = validator(1);
    let signer = Signer::new(validator.private_key.clone(), memberships());

    for epoch in [SWITCH_EPOCH, LAST_EPOCH] {
        let request = Request::new(VIEW, &signer, epoch).expect("the request is made");

        assert_eq!(request.payload.view_number, VIEW, "epoch {epoch}");
        assert_eq!(
            request.payload.key,
            slh_dsa_key(&validator),
            "epoch {epoch}"
        );
        assert_eq!(
            request.payload.key,
            *signer.id(Some(epoch)),
            "epoch {epoch}"
        );
        assert_eq!(
            request.signature,
            ConsensusSignature::Placeholder,
            "epoch {epoch}"
        );
    }
}

// Which requests may be answered.

/// A node whose private key holds no SLH-DSA secret has no key to name a request by in an
/// SLH-DSA epoch. It builds no request there, as before the placeholder: a request named by its
/// BLS key would carry the placeholder, which no responder accepts.
#[test]
fn request_in_an_slh_dsa_epoch_without_an_slh_dsa_secret_is_not_made() {
    let validator = validator(1);
    let signer = Signer::new(bls_only(&validator), memberships());
    assert!(
        Request::new(VIEW, &signer, FIRST_EPOCH).is_ok(),
        "setup: the node makes requests in a BLS epoch"
    );

    for epoch in [SWITCH_EPOCH, LAST_EPOCH] {
        assert!(Request::new(VIEW, &signer, epoch).is_err(), "epoch {epoch}");
    }
}

#[test]
fn validate_from_accepts_a_placeholder_request_named_by_an_slh_dsa_key_its_source_holds() {
    let validator = validator(1);
    let request = unsigned(slh_dsa_key(&validator));

    for source_keys in [
        vec![slh_dsa_key(&validator)],
        vec![bls_key(&validator), slh_dsa_key(&validator)],
    ] {
        assert!(
            request.validate_from(&source_keys),
            "source keys {source_keys:?}"
        );
    }
}

/// Also when the source holds the requester's other key, or no key at all.
#[test]
fn validate_from_rejects_a_request_whose_key_its_source_does_not_hold() {
    let [requester, other] = [1, 2].map(validator);
    let unsigned_request = unsigned(slh_dsa_key(&requester));
    let signed_request = signed(&requester, SchemeId::Bls, VIEW);
    let other_keys = vec![bls_key(&other), slh_dsa_key(&other)];

    for (request, source_keys) in [
        (&unsigned_request, vec![bls_key(&requester)]),
        (&unsigned_request, other_keys.clone()),
        (&unsigned_request, vec![]),
        (&signed_request, vec![slh_dsa_key(&requester)]),
        (&signed_request, other_keys),
    ] {
        assert!(
            !request.validate_from(&source_keys),
            "request of {}, source keys {source_keys:?}",
            request.payload.key
        );
    }
}

/// The placeholder never stands in for a BLS signature.
#[test]
fn validate_from_rejects_a_placeholder_request_named_by_a_bls_key() {
    let requester = validator(1);
    let request = unsigned(bls_key(&requester));

    for source_keys in [
        vec![bls_key(&requester)],
        vec![bls_key(&requester), slh_dsa_key(&requester)],
    ] {
        assert!(
            !request.validate_from(&source_keys),
            "source keys {source_keys:?}"
        );
    }
}

#[test]
fn validate_from_accepts_a_valid_signature_of_either_key_form_its_source_holds() {
    let requester = validator(1);
    let source_keys = [bls_key(&requester), slh_dsa_key(&requester)];

    for scheme in [SchemeId::Bls, SchemeId::SlhDsa] {
        let request = signed(&requester, scheme, VIEW);
        assert!(request.validate_from(&source_keys), "{scheme:?}");
    }
}

/// A signature over another request, or by another key, is rejected for
/// either key form.
#[test]
fn validate_from_rejects_an_invalid_signature_of_either_key_form() {
    let [requester, other] = [1, 2].map(validator);
    let source_keys = [bls_key(&requester), slh_dsa_key(&requester)];

    for scheme in [SchemeId::Bls, SchemeId::SlhDsa] {
        let mut of_another_view = signed(&requester, scheme, VIEW);
        of_another_view.signature = signed(&requester, scheme, VIEW + 1).signature;
        let mut by_another_key = signed(&requester, scheme, VIEW);
        by_another_key.signature = signed(&other, scheme, VIEW).signature;

        for request in [&of_another_view, &by_another_key] {
            assert!(!request.validate_from(&source_keys), "{scheme:?}");
        }
    }
}

/// Only `validate_from`, which knows the source's keys, accepts the
/// placeholder.
#[test]
fn validate_sender_rejects_a_placeholder_request_of_either_key_form() {
    let requester = validator(1);

    for key in [bls_key(&requester), slh_dsa_key(&requester)] {
        assert!(!unsigned(key).validate_sender(&key), "{key}");
    }
}

// Storage records.

/// The record of a VID share of an SLH-DSA epoch carries the placeholder.
#[tokio::test]
async fn stored_vid_share_of_an_slh_dsa_epoch_carries_the_placeholder() {
    let validator = validator(1);
    let signer = Signer::new(validator.private_key.clone(), memberships());

    let stored = store_vid_share(signer, slh_dsa_key(&validator)).await;

    assert_eq!(stored.signature, ConsensusSignature::Placeholder);
}

/// A node whose private key holds no SLH-DSA secret still stores its VID
/// share of an SLH-DSA epoch, with the placeholder.
#[tokio::test]
async fn stored_vid_share_of_an_slh_dsa_epoch_needs_no_slh_dsa_secret() {
    let validator = validator(1);
    let signer = Signer::new(bls_only(&validator), memberships());
    assert!(
        signer.sign(Some(SWITCH_EPOCH), &[]).is_err(),
        "setup: the node cannot sign in an SLH-DSA epoch"
    );

    let stored = store_vid_share(signer, slh_dsa_key(&validator)).await;

    assert_eq!(stored.signature, ConsensusSignature::Placeholder);
}

/// The record of a DA proposal of an SLH-DSA epoch carries the placeholder.
#[tokio::test]
async fn stored_da_proposal_of_an_slh_dsa_epoch_carries_the_placeholder() {
    let validator = validator(1);
    let signer = Signer::new(validator.private_key.clone(), memberships());

    let stored = store_da_proposal(signer).await;

    assert_eq!(stored.data.epoch, Some(SWITCH_EPOCH));
    assert_eq!(stored.signature, ConsensusSignature::Placeholder);
}

/// A node whose private key holds no SLH-DSA secret still stores its DA
/// proposal of an SLH-DSA epoch, with the placeholder.
#[tokio::test]
async fn stored_da_proposal_of_an_slh_dsa_epoch_needs_no_slh_dsa_secret() {
    let validator = validator(1);
    let signer = Signer::new(bls_only(&validator), memberships());
    assert!(
        signer.sign(Some(SWITCH_EPOCH), &[]).is_err(),
        "setup: the node cannot sign in an SLH-DSA epoch"
    );

    let stored = store_da_proposal(signer).await;

    assert_eq!(stored.data.epoch, Some(SWITCH_EPOCH));
    assert_eq!(stored.signature, ConsensusSignature::Placeholder);
}

// The coordinator.

/// A node answers a request named by an SLH-DSA key and carrying the
/// placeholder when the request's source holds that key, and sends the
/// answer there. It does not answer the same kind of request from a source
/// that holds only the requester's BLS key, nor from a source that holds
/// other keys, nor a placeholder request named by a BLS key.
///
/// The node is in its first epoch, a BLS epoch: whether it answers depends on
/// the request and its source, as `ProposalFetchRequest::validate_from`
/// decides, not on the node's own epoch.
#[tokio::test(flavor = "multi_thread")]
async fn coordinator_answers_a_placeholder_request_only_from_a_source_holding_its_slh_dsa_key() {
    let mut node = DualKeyNode::new(0).await;
    let view = node.coordinator.current_view();
    node.hold_proposal(view);
    let peers = [1, 2, 3].map(|index| LatePeer::node(index, &node));
    for peer in &peers {
        node.add_peer(peer);
    }
    let [replayed, bls_named, answered] = peers;
    let replayed_request = unsigned_at(view, replayed.keys.all_keys[1]);

    node.deliver(&replayed_request, vec![replayed.keys.genesis_key]);
    node.deliver(&replayed_request, bls_named.keys.all_keys.clone());
    node.deliver(
        &unsigned_at(view, bls_named.keys.genesis_key),
        bls_named.keys.all_keys.clone(),
    );
    node.deliver(
        &unsigned_at(view, answered.keys.all_keys[1]),
        answered.keys.all_keys.clone(),
    );

    let [to_replayed, to_bls_named, to_answered] = node
        .received_before_marker([replayed, bls_named, answered])
        .await;
    assert_eq!(
        answered_views(&to_answered),
        BTreeSet::from([view]),
        "the request from the source holding its SLH-DSA key is answered; received: \
         {to_answered:#?}"
    );
    assert!(
        answered_views(&to_replayed).is_empty(),
        "a request from a source without its key is answered; received: {to_replayed:#?}"
    );
    assert!(
        answered_views(&to_bls_named).is_empty(),
        "a placeholder request named by a BLS key is answered; received: {to_bls_named:#?}"
    );
}

// A network across the key switch.

/// A node that misses the proposal of a view in an SLH-DSA epoch fetches it
/// with a request that names its SLH-DSA key and carries the placeholder. Its
/// peers answer, and the network decides past the view.
#[tokio::test(flavor = "multi_thread")]
async fn network_fetches_a_missed_proposal_with_an_unsigned_request_after_the_key_switch() {
    /// Leads views 23 and 28, and neither 25 nor 26.
    const FETCHING_NODE: usize = 3;
    /// Block 25, in epoch 3, the first SLH-DSA epoch: no view fails, so views
    /// are blocks.
    const MISSED_VIEW: ViewNumber = ViewNumber::new(25);
    let tap = Arc::new(Mutex::new(FetchTap::default()));
    let mut runner = NetworkRunner::<TestTypesDualKey>::builder()
        .num_nodes(NUM_NODES)
        .epoch_height(EPOCH_HEIGHT)
        .key_switch_epoch(*SWITCH_EPOCH)
        .target_decisions(30)
        .max_runtime(Duration::from_secs(300))
        .drop_inbound(fetch_tap(Arc::clone(&tap), FETCHING_NODE, MISSED_VIEW))
        .build();
    runner.run().await.unwrap();

    // Taken out of the lock, so a failed assertion leaves no poisoned lock for
    // the networks still running.
    let tap = std::mem::take(&mut *tap.lock().unwrap());
    assert!(
        tap.dropped_proposal,
        "setup: the node never received the proposal of view {MISSED_VIEW}"
    );
    let requests: Vec<_> = tap
        .requests
        .iter()
        .filter(|request| request.payload.view_number == MISSED_VIEW)
        .collect();
    assert!(
        !requests.is_empty(),
        "setup: the node fetches the proposal of view {MISSED_VIEW}"
    );
    let slh_dsa_key = TestTypesDualKey::node_keys(FETCHING_NODE).all_keys[1];
    assert_eq!(slh_dsa_key.scheme(), SchemeId::SlhDsa);
    for request in &requests {
        assert_eq!(request.payload.key, slh_dsa_key, "{request:?}");
        assert_eq!(
            request.signature,
            ConsensusSignature::Placeholder,
            "{:?}",
            request.payload
        );
    }
    assert!(
        tap.answered_views.contains(&MISSED_VIEW),
        "the node gets no answer for view {MISSED_VIEW}; answered views: {:?}",
        tap.answered_views
    );
}

/// What [`fetch_tap`] saw.
#[derive(Default)]
struct FetchTap {
    /// Whether it dropped a proposal of the missed view on its way to the
    /// fetching node.
    dropped_proposal: bool,
    /// Every proposal fetch request any node received.
    requests: Vec<Request>,
    /// The views of the proposal fetch responses the fetching node received.
    answered_views: BTreeSet<ViewNumber>,
}

/// A drop predicate that drops the proposals of `missed_view` on their way to
/// `fetching_node` and nothing else, and notes in `tap` every proposal fetch
/// request and the responses to `fetching_node`.
fn fetch_tap(
    tap: Arc<Mutex<FetchTap>>,
    fetching_node: usize,
    missed_view: ViewNumber,
) -> DropInbound<TestTypesDualKey> {
    Arc::new(move |node, message| {
        let mut tap = tap.lock().unwrap();
        match &message.message_type {
            MessageType::Consensus(ConsensusMessage::Proposal(proposal))
                if node == fetching_node && proposal.proposal.data.view_number == missed_view =>
            {
                tap.dropped_proposal = true;
                true
            },
            MessageType::ProposalFetch(ProposalFetchMessage::Request(request)) => {
                tap.requests.push(request.clone());
                false
            },
            MessageType::ProposalFetch(ProposalFetchMessage::Response(proposal))
                if node == fetching_node =>
            {
                tap.answered_views.insert(proposal.data.view_number);
                false
            },
            _ => false,
        }
    })
}

// Helpers.

/// Test validator `index` of [`SEED`], with a BLS and an SLH-DSA secret.
fn validator(index: u64) -> Validator {
    dual_key_validator(SEED, index, U256::from(100), true)
}

/// The private key of `validator` without its SLH-DSA secret.
fn bls_only(validator: &Validator) -> ConsensusPrivKey {
    ConsensusPrivKey::from(validator.private_key.bls().clone())
}

fn bls_key(validator: &Validator) -> ConsensusPubKey {
    ConsensusPubKey::from_private_for(&validator.private_key, SchemeId::Bls).unwrap()
}

fn slh_dsa_key(validator: &Validator) -> ConsensusPubKey {
    ConsensusPubKey::from_private_for(&validator.private_key, SchemeId::SlhDsa).unwrap()
}

/// The memberships of [`VALIDATORS`] validators that switch to SLH-DSA keys at
/// [`SWITCH_EPOCH`], with a stake table for every epoch up to [`LAST_EPOCH`].
fn memberships() -> EpochMembershipCoordinator<TestTypesDualKey> {
    let validators: Vec<_> = (0..VALIDATORS).map(validator).collect();
    let membership: DualKeyMembership = switching_membership(
        &validators,
        &validators,
        EPOCH_HEIGHT,
        FIRST_EPOCH,
        SWITCH_EPOCH,
    );
    for epoch in *FIRST_EPOCH + 2..=*LAST_EPOCH {
        membership.register_epoch(EpochNumber::new(epoch), INITIAL_DRB_RESULT);
    }
    EpochMembershipCoordinator::new(
        membership,
        NonZeroU64::new(EPOCH_HEIGHT).unwrap(),
        &TestStorage::<TestTypesDualKey>::default(),
    )
}

/// A request for [`VIEW`] named by `key`, carrying the placeholder.
fn unsigned(key: ConsensusPubKey) -> Request {
    unsigned_at(VIEW, key)
}

/// A request for `view` named by `key`, carrying the placeholder.
fn unsigned_at(view: ViewNumber, key: ConsensusPubKey) -> Request {
    Request {
        payload: ProposalRequestPayload {
            view_number: view,
            key,
        },
        signature: ConsensusSignature::Placeholder,
    }
}

/// A request for `view` named by the `scheme` key of `validator` and signed
/// with its secret of that scheme over the request's payload.
fn signed(validator: &Validator, scheme: SchemeId, view: ViewNumber) -> Request {
    let payload = ProposalRequestPayload {
        view_number: view,
        key: ConsensusPubKey::from_private_for(&validator.private_key, scheme).unwrap(),
    };
    let signature =
        ConsensusPubKey::sign(&validator.private_key, payload.commit().as_ref(), scheme)
            .expect("the key signs");
    Request { payload, signature }
}

/// Store, through the storage wrapper signing with `signer`, a VID share of
/// [`SWITCH_EPOCH`] whose recipient is `recipient`, and return the stored
/// record.
async fn store_vid_share(
    signer: Signer<TestTypesDualKey>,
    recipient: ConsensusPubKey,
) -> SignedProposal<TestTypesDualKey, VidDisperseShare<TestTypesDualKey>> {
    let share = vid_share(recipient).await;
    let view = share.view_number;
    let inner = TestStorage::<TestTypesDualKey>::default();
    let mut storage = Storage::new(inner.clone(), signer);

    storage.append_vid(share.clone());

    assert_eq!(
        timeout(Duration::from_secs(10), storage.next())
            .await
            .expect("the storage task ends"),
        Some(StorageOutput::Vid(view)),
        "the VID share is stored"
    );
    let stored = inner
        .vids_cloned()
        .await
        .get(&view)
        .and_then(|shares| shares.get(&recipient).cloned())
        .expect("the share is stored");
    assert_eq!(stored.data, VidDisperseShare::V2(share));
    stored
}

/// A VID share of [`SWITCH_EPOCH`] for `recipient`: the share of a test view,
/// moved to that epoch.
async fn vid_share(recipient: ConsensusPubKey) -> VidDisperseShare2<TestTypesDualKey> {
    let test_data = TestData::new(1).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let share = test_data.views[0].vid_share_for(&node_key);
    VidDisperseShare2 {
        view_number: VIEW,
        epoch: Some(SWITCH_EPOCH),
        target_epoch: Some(SWITCH_EPOCH),
        payload_commitment: share.payload_commitment,
        share: share.share,
        recipient_key: recipient,
        common: share.common,
    }
}

/// Store, through the storage wrapper signing with `signer`, a DA proposal of
/// [`SWITCH_EPOCH`], and return the stored record.
async fn store_da_proposal(signer: Signer<TestTypesDualKey>) -> DaRecord {
    let recorder = DaRecorder::default();
    let mut storage = Storage::new(recorder.clone(), signer);
    let block = MockBlock::new();

    storage.append_da(
        VIEW,
        SWITCH_EPOCH,
        block.block.clone(),
        block.metadata,
        VidCommitment::V2(block.payload_commitment),
    );
    timeout(Duration::from_secs(10), storage.flush())
        .await
        .expect("the storage tasks end");

    let stored = recorder.da_at(VIEW).expect("the DA proposal is stored");
    assert_eq!(stored.data.view_number, VIEW);
    stored
}

/// The views of the proposals in the proposal fetch responses among
/// `received`, each listed once: delivery is at least once.
fn answered_views(received: &[Message<TestTypesDualKey, Unchecked>]) -> BTreeSet<ViewNumber> {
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

/// Networks handshake only with networks of the same name.
const NETWORK_NAME: &str = "test-unsigned-requests";
/// The nodes of the network a [`DualKeyNode`] is part of.
const NUM_NODES: usize = 5;

/// A dual-key node of a network that switches to SLH-DSA keys at
/// [`SWITCH_EPOCH`], with the connect info of every node of that network.
struct DualKeyNode {
    coordinator: Coordinator<TestTypesDualKey, TestStorage<TestTypesDualKey>>,
    key: ConsensusPubKey,
    connect_infos: Vec<PeerConnectInfo>,
    keypairs: Vec<Keypair>,
    /// Kept open for the leaf fetcher of the node's membership.
    _external_tx: async_broadcast::Sender<ExternalMessage>,
}

impl DualKeyNode {
    /// Node `index`, in its first view.
    async fn new(index: usize) -> Self {
        let keypairs: Vec<_> = (0..NUM_NODES)
            .map(|node| {
                Keypair::derive_from::<ConsensusPubKey>(
                    &TestTypesDualKey::node_keys(node).private_key,
                )
                .expect("a test key derives an x25519 key")
            })
            .collect();
        let connect_infos: Vec<_> = keypairs
            .iter()
            .map(|keypair| PeerConnectInfo {
                x25519_key: keypair.public_key(),
                p2p_addr: NetAddr::Inet(
                    Ipv4Addr::LOCALHOST.into(),
                    test_utils::reserve_tcp_port().expect("a free port"),
                ),
            })
            .collect();
        let keys = TestTypesDualKey::node_keys(index);
        let setup = MembershipSetup {
            num_nodes: NUM_NODES,
            epoch_height: EPOCH_HEIGHT,
            schedule: None,
            connect_infos: &connect_infos,
            key_switch_epoch: Some(SWITCH_EPOCH),
        };
        let (memberships, storage, client, external_tx) =
            TestTypesDualKey::membership(&setup, keys.genesis_key, TestStorage::default());
        let network = Cliquenet::create(
            NETWORK_NAME,
            keys.genesis_key,
            keypairs[index].clone(),
            connect_infos[index].p2p_addr.clone(),
            vec![],
            None,
            test_upgrade_lock(),
            Box::new(NoMetrics),
        )
        .await
        .expect("cliquenet creation should succeed");
        let coordinator = build_test_coordinator(
            index as u64,
            keys.private_key,
            network,
            memberships,
            storage,
            client,
            EPOCH_HEIGHT,
            Duration::from_secs(60),
            FETCH_GRACE,
            UpgradeSetup {
                lock: test_upgrade_lock(),
                config: UpgradeConfig::default(),
            },
            mpsc::unbounded_channel().0,
        )
        .await;
        Self {
            coordinator,
            key: keys.genesis_key,
            connect_infos,
            keypairs,
            _external_tx: external_tx,
        }
    }

    /// Hold a signed proposal for `view`, which a fetch for the view is
    /// answered with.
    fn hold_proposal(&mut self, view: ViewNumber) {
        let mut proposal = build_genesis_proposal(self.coordinator.last_decided_leaf());
        proposal.view_number = view;
        let signature = ConsensusPubKey::sign(
            &TestTypesDualKey::node_keys(0).private_key,
            &[],
            SchemeId::Bls,
        )
        .unwrap();
        self.coordinator
            .consensus_mut()
            .seed_signed_proposals([SignedProposal::new(proposal, signature)]);
        assert!(
            !self
                .coordinator
                .consensus()
                .signed_proposals_for_fetch(&view)
                .is_empty(),
            "setup: the node answers a fetch for view {view} with its proposal"
        );
    }

    /// Bind both keys of `peer` to its address in the node's peer map, so the
    /// node sends to either key there.
    fn add_peer(&mut self, peer: &LatePeer) {
        let peers = peer
            .keys
            .all_keys
            .iter()
            .map(|key| {
                (
                    *key,
                    (peer.info.x25519_key.into(), peer.info.p2p_addr.clone()),
                )
            })
            .collect();
        self.coordinator
            .network_mut()
            .add_peers(Role::Active, peers)
            .expect("the network should accept the peer");
    }

    /// Give the node `request`, in an envelope that names the request's key,
    /// from a transport source the node's peer map binds `source_keys` to.
    fn deliver(&mut self, request: &Request, source_keys: Vec<ConsensusPubKey>) {
        let message = Message::<TestTypesDualKey, Unchecked> {
            sender: request.payload.key,
            message_type: MessageType::ProposalFetch(ProposalFetchMessage::Request(
                request.clone(),
            )),
        };
        let input = self.coordinator.on_network_message(Inbound {
            message,
            source_keys,
        });
        assert!(input.is_none(), "a fetch request gives consensus no input");
    }

    /// Broadcast a marker in the node's current view, start each of `peers`,
    /// and return what each receives before the marker.
    async fn received_before_marker<const N: usize>(
        &self,
        peers: [LatePeer; N],
    ) -> [Vec<Message<TestTypesDualKey, Unchecked>>; N] {
        // A certificate at view 0, which no message under test carries.
        let marker_cert = build_genesis_cert1(self.coordinator.last_decided_leaf());
        let marker = Message {
            sender: self.key,
            message_type: MessageType::Consensus(ConsensusMessage::HighQc(marker_cert.clone())),
        };
        self.coordinator
            .network()
            .sender()
            .broadcast(self.coordinator.current_view(), &marker)
            .unwrap();

        let node = (self.key, self.connect_infos[0].clone());
        let mut all = Vec::new();
        for peer in peers {
            let mut network = peer.start(node.clone()).await;
            all.push(received_until(&mut network, &marker_cert).await);
        }
        all.try_into()
            .unwrap_or_else(|_| unreachable!("one list per peer"))
    }
}

/// The messages `network` receives before the certificate `marker`.
async fn received_until(
    network: &mut Cliquenet<TestTypesDualKey>,
    marker: &Certificate1<TestTypesDualKey>,
) -> Vec<Message<TestTypesDualKey, Unchecked>> {
    let mut received = Vec::new();
    loop {
        let message = timeout(Duration::from_secs(30), network.receive())
            .await
            .expect("the marker should arrive")
            .unwrap()
            .message;
        if matches!(
            &message.message_type,
            MessageType::Consensus(ConsensusMessage::HighQc(cert)) if cert == marker
        ) {
            return received;
        }
        received.push(message);
    }
}

/// Another node of a [`DualKeyNode`]'s network, at its own address, that
/// starts listening only when told to, so it receives what the node queued
/// for it before then.
struct LatePeer {
    keys: super::common::runner_types::NodeKeys<TestTypesDualKey>,
    keypair: Keypair,
    info: PeerConnectInfo,
}

impl LatePeer {
    /// Node `index` of `node`'s network, at the address `node` knows for it.
    fn node(index: usize, node: &DualKeyNode) -> Self {
        Self {
            keys: TestTypesDualKey::node_keys(index),
            keypair: node.keypairs[index].clone(),
            info: node.connect_infos[index].clone(),
        }
    }

    /// Start listening, with `node` as the only party.
    async fn start(self, node: (ConsensusPubKey, PeerConnectInfo)) -> Cliquenet<TestTypesDualKey> {
        Cliquenet::create(
            NETWORK_NAME,
            self.keys.genesis_key,
            self.keypair,
            self.info.p2p_addr,
            [node],
            None,
            test_upgrade_lock(),
            Box::new(NoMetrics),
        )
        .await
        .unwrap()
    }
}

/// Storage that records the DA proposals it is given, and keeps the rest in a
/// [`TestStorage`].
#[derive(Clone, Default)]
struct DaRecorder {
    inner: TestStorage<TestTypesDualKey>,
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
impl StorageTrait<TestTypesDualKey> for DaRecorder {
    async fn append_vid(
        &self,
        proposal: &SignedProposal<TestTypesDualKey, VidDisperseShare<TestTypesDualKey>>,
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
        proposal: &SignedProposal<TestTypesDualKey, QuorumProposalWrapper<TestTypesDualKey>>,
    ) -> anyhow::Result<()> {
        StorageTrait::append_proposal_wrapper(&self.inner, proposal).await
    }

    async fn record_action(&self, view: ViewNumber, action: HotShotAction) -> anyhow::Result<()> {
        StorageTrait::record_action(&self.inner, view, action).await
    }

    async fn update_state_cert(
        &self,
        state_cert: LightClientStateUpdateCertificateV2<TestTypesDualKey>,
    ) -> anyhow::Result<()> {
        StorageTrait::update_state_cert(&self.inner, state_cert).await
    }

    async fn update_decided_upgrade_certificate(
        &self,
        decided_upgrade_certificate: Option<UpgradeCertificate<TestTypesDualKey>>,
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
        block_header: <TestTypesDualKey as NodeType>::BlockHeader,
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
impl NewProtocolStorage<TestTypesDualKey> for DaRecorder {
    async fn append_high_qc2(&self, high_qc: Certificate1<TestTypesDualKey>) -> anyhow::Result<()> {
        NewProtocolStorage::append_high_qc2(&self.inner, high_qc).await
    }

    async fn load_high_qc2(&self) -> anyhow::Result<Option<Certificate1<TestTypesDualKey>>> {
        NewProtocolStorage::load_high_qc2(&self.inner).await
    }

    async fn append_boundary_qc2(&self, qc: Certificate1<TestTypesDualKey>) -> anyhow::Result<()> {
        NewProtocolStorage::append_boundary_qc2(&self.inner, qc).await
    }

    async fn load_boundary_qc2(&self) -> anyhow::Result<Option<Certificate1<TestTypesDualKey>>> {
        NewProtocolStorage::load_boundary_qc2(&self.inner).await
    }

    async fn append_boundary_cert2(
        &self,
        leaf_view: ViewNumber,
        cert2: Certificate2<TestTypesDualKey>,
    ) -> anyhow::Result<()> {
        NewProtocolStorage::append_boundary_cert2(&self.inner, leaf_view, cert2).await
    }
}
