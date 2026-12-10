use std::sync::Arc;

use async_broadcast::Sender;
use hotshot_example_types::{
    block_types::{TestBlockHeader, TestBlockPayload, TestTransaction},
    dual_key::{DualKeyMembership, dual_key_validator, switching_membership},
    membership::{TestableMembership, fetcher::ExternalMessage},
    node_stake::TestNodeStakes,
    node_types::{TestTypes, TestTypesDualKey},
    state_types::{TestInstanceState, TestValidatedState},
    storage_types::TestStorage,
};
use hotshot_types::{
    PeerConnectInfo, ValidatorConfig,
    consensus_pub_key::ConsensusPubKey,
    consensus_signature::ConsensusPrivKey,
    data::EpochNumber,
    epoch_membership::EpochMembershipCoordinator,
    signature_key::{BLSPubKey, SchnorrPubKey},
    traits::{
        node_implementation::NodeType,
        signature_key::{SchemeId, SignatureKey},
    },
    x25519::Keypair,
};

use crate::{
    client::{ClientLeafFetcherNetwork, CoordinatorClient},
    tests::common::utils::{
        StakeTableSchedule, epoch_length_or_single_epoch, mock_membership_with_client,
        mock_membership_with_client_and_schedule,
    },
};

/// A node's membership, its storage, the client its leaf fetcher sends
/// through, and the sender of the external messages the leaf fetcher reads.
pub type NodeMembership<T> = (
    EpochMembershipCoordinator<T>,
    TestStorage<T>,
    CoordinatorClient<T>,
    Sender<ExternalMessage>,
);

/// A node type the multi-node runner can run: the test block, transaction and
/// state types, with keys of seed `[0; 32]` indexed by node.
pub trait RunnerTypes:
    NodeType<
        BlockHeader = TestBlockHeader,
        BlockPayload = TestBlockPayload,
        Transaction = TestTransaction,
        ValidatedState = TestValidatedState,
        InstanceState = TestInstanceState,
        StateSignatureKey = SchnorrPubKey,
        SignatureKey: SignatureKey<PrivateKey = ConsensusPrivKey>,
    >
{
    /// The keys of node `index`.
    fn node_keys(index: usize) -> NodeKeys<Self>;

    /// The membership of a node whose key at genesis is `own_key`.
    fn membership(
        setup: &MembershipSetup<'_>,
        own_key: Self::SignatureKey,
        storage: TestStorage<Self>,
    ) -> NodeMembership<Self>;
}

/// The keys of one node.
pub struct NodeKeys<T: NodeType> {
    /// The key the node is named by at genesis, which its network takes as
    /// its own key.
    pub genesis_key: T::SignatureKey,
    /// Every key peers may receive messages from the node under. They all
    /// share the node's one x25519 key and address.
    pub all_keys: Vec<T::SignatureKey>,
    pub private_key: ConsensusPrivKey,
}

/// What every node's membership is built from.
pub struct MembershipSetup<'a> {
    pub num_nodes: usize,
    pub epoch_height: u64,
    pub schedule: Option<&'a StakeTableSchedule>,
    /// Every node's connect info, by node index.
    pub connect_infos: &'a [PeerConnectInfo],
    /// The epoch from which a dual-key network names validators by their
    /// SLH-DSA keys.
    pub key_switch_epoch: Option<EpochNumber>,
}

impl RunnerTypes for TestTypes {
    fn node_keys(index: usize) -> NodeKeys<Self> {
        let (key, private_key) = BLSPubKey::generated_from_seed_indexed([0u8; 32], index as u64);
        NodeKeys {
            genesis_key: key,
            all_keys: vec![key],
            private_key,
        }
    }

    fn membership(
        setup: &MembershipSetup<'_>,
        own_key: BLSPubKey,
        storage: TestStorage<Self>,
    ) -> NodeMembership<Self> {
        assert!(
            setup.key_switch_epoch.is_none(),
            "a BLS-only network has no key switch"
        );
        match setup.schedule {
            Some(schedule) => mock_membership_with_client_and_schedule(
                setup.num_nodes,
                setup.epoch_height,
                own_key,
                storage,
                schedule,
                setup.connect_infos,
            ),
            None => {
                mock_membership_with_client(setup.num_nodes, setup.epoch_height, own_key, storage)
            },
        }
    }
}

impl RunnerTypes for TestTypesDualKey {
    fn node_keys(index: usize) -> NodeKeys<Self> {
        let validator = dual_key_test_validator(index);
        let slh_dsa_key =
            ConsensusPubKey::from_private_for(&validator.private_key, SchemeId::SlhDsa)
                .expect("a dual-key validator holds an SLH-DSA secret");
        NodeKeys {
            genesis_key: validator.public_key,
            all_keys: vec![validator.public_key, slh_dsa_key],
            private_key: validator.private_key,
        }
    }

    /// Every member carries connect info: at an epoch change the network adds
    /// a member's SLH-DSA key to its peers only from that.
    fn membership(
        setup: &MembershipSetup<'_>,
        own_key: ConsensusPubKey,
        storage: TestStorage<Self>,
    ) -> NodeMembership<Self> {
        assert!(
            setup.schedule.is_none(),
            "stake table schedules are not supported for TestTypesDualKey"
        );
        let switch_epoch = setup
            .key_switch_epoch
            .expect("a dual-key network needs key_switch_epoch");
        let validators: Vec<_> = (0..setup.num_nodes)
            .map(|index| {
                with_connect_info(dual_key_test_validator(index), &setup.connect_infos[index])
            })
            .collect();
        let membership = switching_membership(
            &validators,
            &validators,
            setup.epoch_height,
            EpochNumber::genesis(),
            switch_epoch,
        );
        let fetcher_key = slh_dsa_key_of(&validators, &own_key);
        dual_key_membership_coordinator(membership, setup.epoch_height, fetcher_key, storage)
    }
}

/// Dual-key validator `index`, with the stake and DA seat a [`TestTypes`] node
/// of the same index has.
fn dual_key_test_validator(index: usize) -> ValidatorConfig<TestTypesDualKey> {
    let index = index as u64;
    dual_key_validator([0u8; 32], index, TestNodeStakes::default().get(index), true)
}

/// `validator` with the x25519 key of its private key and the address of
/// `connect_info`.
///
/// # Panics
/// If that x25519 key is not the one in `connect_info`, the key the runner
/// gave the node's network.
fn with_connect_info(
    mut validator: ValidatorConfig<TestTypesDualKey>,
    connect_info: &PeerConnectInfo,
) -> ValidatorConfig<TestTypesDualKey> {
    let keypair = Keypair::derive_from::<ConsensusPubKey>(&validator.private_key)
        .expect("a test key derives an x25519 key");
    assert_eq!(
        keypair.public_key(),
        connect_info.x25519_key,
        "the membership's x25519 key differs from the network's"
    );
    validator.x25519_keypair = Some(keypair);
    validator.p2p_addr = Some(connect_info.p2p_addr.clone());
    validator
}

/// The SLH-DSA key of the validator whose BLS key is `bls_key`.
///
/// A dual-key node's leaf fetcher sends under it. A peer's network keeps the
/// keys of its epoch and of the epochs on each side, and drops messages from
/// any other key: SLH-DSA keys are in that window from the epoch before the
/// switch on, BLS keys only up to the epoch after it. A node that catches up
/// asks peers past the switch, so it needs the SLH-DSA key. A node that asked
/// for a leaf while its peers were two or more epochs before the switch would
/// get no answer until they reach the epoch before it; no test restarts that
/// early.
fn slh_dsa_key_of(
    validators: &[ValidatorConfig<TestTypesDualKey>],
    bls_key: &ConsensusPubKey,
) -> ConsensusPubKey {
    let validator = validators
        .iter()
        .find(|validator| validator.public_key == *bls_key)
        .expect("a node's genesis key is a validator's BLS key");
    ConsensusPubKey::from_private_for(&validator.private_key, SchemeId::SlhDsa)
        .expect("a dual-key validator holds an SLH-DSA secret")
}

/// `membership` with a leaf fetcher sending under `fetcher_key`, as a
/// coordinator that computes DRB results instantly: the steps
/// `mock_membership_core` takes for [`TestTypes`].
fn dual_key_membership_coordinator(
    membership: DualKeyMembership,
    epoch_height: u64,
    fetcher_key: ConsensusPubKey,
    storage: TestStorage<TestTypesDualKey>,
) -> NodeMembership<TestTypesDualKey> {
    let client = CoordinatorClient::<TestTypesDualKey>::default();
    let leaf_fetcher_network = Arc::new(ClientLeafFetcherNetwork::new(client.handle().clone()));
    // Overflow is enabled so slow listeners don't stall the Coordinator.
    let (mut external_events_tx, mut external_events_rx) =
        async_broadcast::broadcast::<ExternalMessage>(1024);
    external_events_tx.set_overflow(true);
    external_events_rx.set_overflow(true);
    membership.set_leaf_fetcher(
        leaf_fetcher_network,
        storage.clone(),
        fetcher_key,
        external_events_rx,
    );

    let coordinator = EpochMembershipCoordinator::new(
        membership,
        epoch_length_or_single_epoch(epoch_height),
        &TestStorage::default(),
    );
    coordinator.set_drb_difficulty_selector(Arc::new(|_version| Box::pin(async { 0u64 })));
    (coordinator, storage, client, external_events_tx)
}
