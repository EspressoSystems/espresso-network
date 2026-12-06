use async_broadcast::Sender;
use hotshot_example_types::{
    block_types::{TestBlockHeader, TestBlockPayload, TestTransaction},
    membership::fetcher::ExternalMessage,
    node_types::TestTypes,
    state_types::{TestInstanceState, TestValidatedState},
    storage_types::TestStorage,
};
use hotshot_types::{
    PeerConnectInfo,
    consensus_signature::ConsensusPrivKey,
    epoch_membership::EpochMembershipCoordinator,
    signature_key::{BLSPubKey, SchnorrPubKey},
    traits::{node_implementation::NodeType, signature_key::SignatureKey},
};

use crate::{
    client::CoordinatorClient,
    tests::common::utils::{
        StakeTableSchedule, mock_membership_with_client, mock_membership_with_client_and_schedule,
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
