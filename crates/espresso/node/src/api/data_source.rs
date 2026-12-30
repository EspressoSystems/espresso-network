use std::{collections::HashMap, time::Duration};

use alloy::primitives::Address;
use anyhow::Context;
use async_trait::async_trait;
use committable::Commitment;
use espresso_api::v1::{
    database::{MigrationStatus, TableSize},
    node::StakeTableWithEpochNumber,
    status::NodePublicKeys,
};
use espresso_types::{
    Certificate2, FeeAccount, FeeAccountProof, FeeMerkleTree, Leaf2, NodeState, PubKey,
    Transaction, ValidatorAccounts,
    config::PublicNetworkConfig,
    v0::traits::PersistenceOptions,
    v0_3::{
        AuthenticatedValidator, ChainConfig, RegisteredValidator, RewardAccountProofV1,
        RewardAccountQueryDataV1, RewardAccountV1, RewardAmount, RewardMerkleTreeV1,
        StakeTableEvent,
    },
    v0_4::{RewardAccountProofV2, RewardAccountQueryDataV2, RewardAccountV2, RewardMerkleTreeV2},
};
use futures::future::{BoxFuture, Future};
use hotshot_query_service::{
    availability::{AvailabilityDataSource, BlockQueryData, LeafQueryData, VidCommonQueryData},
    data_source::{UpdateDataSource, VersionedDataSource},
    fetching::provider::AnyProvider,
    node::NodeDataSource,
    status::StatusDataSource,
};
use hotshot_types::{
    PeerConfig,
    data::{EpochNumber, VidShare, ViewNumber},
    light_client::LCV3StateSignatureRequestBody,
    signature_key::BLSPubKey,
    simple_certificate::LightClientStateUpdateCertificateV2,
    traits::node_implementation::NodeType,
};
use indexmap::IndexMap;
use light_client::{state::LightClientOptions, storage::LightClientDbOptions};
use url::Url;

use super::{
    AccountQueryData, BlocksFrontier, fs,
    options::{Options, Query},
};
use crate::{
    SeqTypes, U256,
    api::{ApiState, LightClientProvider},
    persistence,
    state_cert::StateCertFetchError,
};

pub trait DataSourceOptions: PersistenceOptions {
    type DataSource: SequencerDataSource<Options = Self>;

    fn enable_query_module(&self, opt: Options, query: Query) -> Options;

    /// Where a node on this storage keeps its light client database.
    fn light_client_db(&self, query: &Query) -> anyhow::Result<LightClientDbOptions>;
}

impl DataSourceOptions for persistence::fs::Options {
    type DataSource = fs::DataSource;

    fn enable_query_module(&self, opt: Options, query: Query) -> Options {
        opt.query_fs(query, self.clone())
    }

    fn light_client_db(&self, query: &Query) -> anyhow::Result<LightClientDbOptions> {
        Ok(LightClientDbOptions::Sqlite(query.sqlite_light_client_db()))
    }
}

/// A data source with sequencer-specific functionality.
///
/// This trait extends the generic [`AvailabilityDataSource`] with some additional data needed to
/// provided sequencer-specific endpoints.
#[async_trait]
pub trait SequencerDataSource:
    AvailabilityDataSource<SeqTypes>
    + NodeDataSource<SeqTypes>
    + StatusDataSource
    + UpdateDataSource<SeqTypes>
    + VersionedDataSource
    + Sized
{
    type Options: DataSourceOptions<DataSource = Self>;

    /// Instantiate a data source from command line options.
    async fn create(opt: Self::Options, provider: Provider, reset: bool) -> anyhow::Result<Self>;
}

/// Provider for fetching missing data for the query service.
pub type Provider = AnyProvider<SeqTypes>;

/// Create a provider for fetching missing data from a list of peer query services.
pub(super) async fn provider(
    peers: impl IntoIterator<Item = Url>,
    state: &ApiState,
    opt: LightClientOptions,
    db_opt: LightClientDbOptions,
) -> anyhow::Result<Provider> {
    Ok(Provider::default().with_provider(LightClientProvider::new(
        peers,
        state.clone(),
        opt,
        db_opt,
    )?))
}

pub(crate) trait SubmitDataSource {
    fn submit(
        &self,
        tx: Transaction,
    ) -> impl Send + Future<Output = anyhow::Result<Commitment<Transaction>>>;
}

pub(crate) trait HotShotConfigDataSource {
    fn get_config(&self) -> impl Send + Future<Output = PublicNetworkConfig>;
}

#[async_trait]
pub(crate) trait StateSignatureDataSource {
    async fn get_state_signature(&self, height: u64) -> Option<LCV3StateSignatureRequestBody>;
}

pub(crate) trait NodeStateDataSource {
    fn node_state(&self) -> impl Send + Future<Output = NodeState>;
}

pub(crate) trait NodeKeysDataSource {
    fn node_public_keys(&self) -> impl Send + Future<Output = Option<NodePublicKeys>>;
}

pub(crate) trait TokenDataSource<T: NodeType> {
    fn get_initial_supply_l1(&self) -> impl Send + Future<Output = anyhow::Result<U256>>;
    fn get_total_supply_l1(&self) -> impl Send + Future<Output = anyhow::Result<U256>>;
    fn get_decided_header(&self) -> impl Send + Future<Output = espresso_types::Header>;
}

/// A stake table and the L1 account of each validator in it, by the key the table names it by.
///
/// Both come from one read of the epoch's membership, so the accounts are this table's. A
/// configured table has none.
pub(crate) struct StakeTableAccounts<T: NodeType> {
    pub table: StakeTableWithEpochNumber<T>,
    pub accounts: ValidatorAccounts,
}

pub(crate) trait StakeTableDataSource<T: NodeType> {
    /// Get the stake table for a given epoch, with its accounts
    fn get_stake_table(
        &self,
        epoch: EpochNumber,
    ) -> impl Send + Future<Output = anyhow::Result<StakeTableAccounts<T>>>;

    /// Get the stake table for the current epoch, with its accounts
    fn get_stake_table_current(
        &self,
    ) -> impl Send + Future<Output = anyhow::Result<StakeTableAccounts<T>>>;

    /// Get the DA stake table for a given epoch
    fn get_da_stake_table(
        &self,
        epoch: EpochNumber,
    ) -> impl Send + Future<Output = anyhow::Result<Vec<PeerConfig<T>>>>;

    /// Get the DA stake table for the current epoch if not provided
    fn get_da_stake_table_current(
        &self,
    ) -> impl Send + Future<Output = anyhow::Result<StakeTableWithEpochNumber<T>>>;

    /// Get all the validators
    fn get_validators(
        &self,
        epoch: EpochNumber,
    ) -> impl Send + Future<Output = anyhow::Result<IndexMap<Address, AuthenticatedValidator<BLSPubKey>>>>;

    fn get_block_reward(
        &self,
        epoch: Option<EpochNumber>,
    ) -> impl Send + Future<Output = anyhow::Result<Option<RewardAmount>>>;
    /// Get the current proposal participation.
    fn current_proposal_participation(&self) -> impl Send + Future<Output = HashMap<PubKey, f64>>;

    /// Get the proposal participation for a given epoch.
    fn proposal_participation(
        &self,
        epoch: EpochNumber,
    ) -> impl Send + Future<Output = HashMap<PubKey, f64>>;
    /// Get the current vote participation.
    fn current_vote_participation(&self) -> impl Send + Future<Output = HashMap<PubKey, f64>>;

    /// Get the vote participation for a given epoch.
    fn vote_participation(
        &self,
        epoch: EpochNumber,
    ) -> impl Send + Future<Output = HashMap<PubKey, f64>>;

    /// The L1 account of each validator whose participation in `epoch` is reported, by the key the
    /// participation names it by. `None` is the current participation.
    fn participation_accounts(
        &self,
        epoch: Option<EpochNumber>,
    ) -> impl Send + Future<Output = ValidatorAccounts>;

    fn get_all_validators(
        &self,
        epoch: EpochNumber,
        offset: u64,
        limit: u64,
    ) -> impl Send + Future<Output = anyhow::Result<Vec<RegisteredValidator<BLSPubKey>>>>;

    /// Get stake table events from L1 blocks `from_l1_block..=to_l1_block`.
    fn stake_table_events(
        &self,
        from_l1_block: u64,
        to_l1_block: u64,
    ) -> impl Send + Future<Output = anyhow::Result<Vec<StakeTableEvent>>>;
}

// Thin wrapper trait to access persistence methods from API handlers
#[async_trait]
pub(crate) trait StateCertDataSource {
    async fn get_state_cert_by_epoch(
        &self,
        epoch: u64,
    ) -> anyhow::Result<Option<LightClientStateUpdateCertificateV2<SeqTypes>>>;

    async fn insert_state_cert(
        &self,
        epoch: u64,
        cert: LightClientStateUpdateCertificateV2<SeqTypes>,
    ) -> anyhow::Result<()>;
}

pub(crate) trait CatchupDataSource: Sync {
    /// Get the state of the requested `account`.
    ///
    /// The state is fetched from a snapshot at the given height and view, which _must_ correspond!
    /// `height` is provided to simplify lookups for backends where data is not indexed by view.
    /// This function is intended to be used for catchup, so `view` should be no older than the last
    /// decided view.
    fn get_account(
        &self,
        instance: &NodeState,
        height: u64,
        view: ViewNumber,
        account: FeeAccount,
    ) -> impl Send + Future<Output = anyhow::Result<AccountQueryData>> {
        async move {
            let tree = self
                .get_accounts(instance, height, view, &[account])
                .await?;
            let (proof, balance) = FeeAccountProof::prove(&tree, account.into()).context(
                format!("account {account} not available for height {height}, view {view}"),
            )?;
            Ok(AccountQueryData { balance, proof })
        }
    }

    /// Get the state of the requested `accounts`.
    ///
    /// The state is fetched from a snapshot at the given height and view, which _must_ correspond!
    /// `height` is provided to simplify lookups for backends where data is not indexed by view.
    /// This function is intended to be used for catchup, so `view` should be no older than the last
    /// decided view.
    fn get_accounts(
        &self,
        instance: &NodeState,
        height: u64,
        view: ViewNumber,
        accounts: &[FeeAccount],
    ) -> impl Send + Future<Output = anyhow::Result<FeeMerkleTree>>;

    /// Get the blocks Merkle tree frontier.
    ///
    /// The state is fetched from a snapshot at the given height and view, which _must_ correspond!
    /// `height` is provided to simplify lookups for backends where data is not indexed by view.
    /// This function is intended to be used for catchup, so `view` should be no older than the last
    /// decided view.
    fn get_frontier(
        &self,
        instance: &NodeState,
        height: u64,
        view: ViewNumber,
    ) -> impl Send + Future<Output = anyhow::Result<BlocksFrontier>>;

    fn get_chain_config(
        &self,
        commitment: Commitment<ChainConfig>,
    ) -> impl Send + Future<Output = anyhow::Result<ChainConfig>>;

    fn get_leaf_chain(
        &self,
        _height: u64,
    ) -> impl Send + Future<Output = anyhow::Result<Vec<Leaf2>>> {
        async { anyhow::bail!("leaf chain catchup is not supported for this data source") }
    }

    /// Load the cert2 stored at exactly `height`, if one exists.
    ///
    /// Returns `None` when no cert2 is stored at exactly `height`.
    fn get_cert2(
        &self,
        _height: u64,
    ) -> impl Send + Future<Output = anyhow::Result<Option<Certificate2<SeqTypes>>>> {
        async { Ok(None) }
    }

    /// Get the state of the requested `account`.
    ///
    /// The state is fetched from a snapshot at the given height and view, which _must_ correspond!
    /// `height` is provided to simplify lookups for backends where data is not indexed by view.
    /// This function is intended to be used for catchup, so `view` should be no older than the last
    /// decided view.
    fn get_reward_account_v2(
        &self,
        instance: &NodeState,
        height: u64,
        view: ViewNumber,
        account: RewardAccountV2,
    ) -> impl Send + Future<Output = anyhow::Result<RewardAccountQueryDataV2>> {
        async move {
            let tree = self
                .get_reward_accounts_v2(instance, height, view, &[account])
                .await?;
            let (proof, balance) = RewardAccountProofV2::prove(&tree, account.into()).context(
                format!("reward account {account} not available for height {height}, view {view}"),
            )?;
            Ok(RewardAccountQueryDataV2 { balance, proof })
        }
    }

    fn get_reward_accounts_v2(
        &self,
        instance: &NodeState,
        height: u64,
        view: ViewNumber,
        accounts: &[RewardAccountV2],
    ) -> impl Send + Future<Output = anyhow::Result<RewardMerkleTreeV2>>;

    fn get_reward_account_v1(
        &self,
        instance: &NodeState,
        height: u64,
        view: ViewNumber,
        account: RewardAccountV1,
    ) -> impl Send + Future<Output = anyhow::Result<RewardAccountQueryDataV1>> {
        async move {
            let tree = self
                .get_reward_accounts_v1(instance, height, view, &[account])
                .await?;
            let (proof, balance) = RewardAccountProofV1::prove(&tree, account.into()).context(
                format!("reward account {account} not available for height {height}, view {view}"),
            )?;
            Ok(RewardAccountQueryDataV1 { balance, proof })
        }
    }

    fn get_reward_accounts_v1(
        &self,
        instance: &NodeState,
        height: u64,
        view: ViewNumber,
        accounts: &[RewardAccountV1],
    ) -> impl Send + Future<Output = anyhow::Result<RewardMerkleTreeV1>>;

    fn get_reward_merkle_tree_v2(
        &self,
        height: u64,
        view: ViewNumber,
    ) -> impl Send + Future<Output = anyhow::Result<Vec<u8>>>;

    fn get_state_cert(
        &self,
        epoch: u64,
    ) -> impl Send + Future<Output = anyhow::Result<LightClientStateUpdateCertificateV2<SeqTypes>>>;
}

pub trait RequestResponseDataSource<Types: NodeType> {
    fn request_vid_shares(
        &self,
        block_number: u64,
        vid_common_data: VidCommonQueryData<Types>,
        duration: Duration,
    ) -> impl Future<Output = BoxFuture<'static, anyhow::Result<Vec<VidShare>>>> + Send;
}

#[async_trait]
pub trait StateCertFetchingDataSource<Types: NodeType> {
    async fn request_state_cert(
        &self,
        epoch: u64,
        timeout: Duration,
    ) -> Result<LightClientStateUpdateCertificateV2<Types>, StateCertFetchError>;
}

/// Data source for database metadata and statistics.
///
/// This trait is only implemented by SQL-based storage backends (PostgreSQL and SQLite).
pub(crate) trait DatabaseMetadataSource {
    /// Get the sizes of all tables in the database.
    fn get_table_sizes(&self) -> impl Send + Future<Output = anyhow::Result<Vec<TableSize>>>;

    /// Get the status of all deferred background migrations.
    fn get_migration_status(
        &self,
    ) -> impl Send + Future<Output = anyhow::Result<Vec<MigrationStatus>>>;
}

// ============================================================================
// Arc delegation implementations
// ============================================================================
// These implementations allow Arc<T> to implement the data source traits
// when T implements them, which is necessary for NodeApiStateImpl to work
// with Arc-wrapped data sources.

use std::sync::Arc;

#[async_trait]
impl<D> StateCertDataSource for Arc<D>
where
    D: StateCertDataSource + Sync + Send,
{
    async fn get_state_cert_by_epoch(
        &self,
        epoch: u64,
    ) -> anyhow::Result<Option<LightClientStateUpdateCertificateV2<SeqTypes>>> {
        (*self).get_state_cert_by_epoch(epoch).await
    }

    async fn insert_state_cert(
        &self,
        epoch: u64,
        cert: LightClientStateUpdateCertificateV2<SeqTypes>,
    ) -> anyhow::Result<()> {
        (*self).insert_state_cert(epoch, cert).await
    }
}

impl<Types, D> RequestResponseDataSource<Types> for Arc<D>
where
    Types: NodeType,
    D: RequestResponseDataSource<Types> + Send + Sync,
{
    async fn request_vid_shares(
        &self,
        block_number: u64,
        vid_common_data: VidCommonQueryData<Types>,
        timeout_duration: Duration,
    ) -> BoxFuture<'static, anyhow::Result<Vec<VidShare>>> {
        self.as_ref()
            .request_vid_shares(block_number, vid_common_data, timeout_duration)
            .await
    }
}

#[async_trait]
impl<Types, D> StateCertFetchingDataSource<Types> for Arc<D>
where
    Types: NodeType,
    D: StateCertFetchingDataSource<Types> + Sync + Send,
{
    async fn request_state_cert(
        &self,
        epoch: u64,
        timeout: Duration,
    ) -> Result<LightClientStateUpdateCertificateV2<Types>, StateCertFetchError> {
        (*self).request_state_cert(epoch, timeout).await
    }
}

#[async_trait]
impl<T, D> StakeTableDataSource<T> for Arc<D>
where
    T: NodeType,
    D: StakeTableDataSource<T> + Sync + Send,
{
    fn get_stake_table(
        &self,
        epoch: EpochNumber,
    ) -> impl Send + Future<Output = anyhow::Result<StakeTableAccounts<T>>> {
        let this = self.clone();
        async move { (*this).get_stake_table(epoch).await }
    }

    fn get_stake_table_current(
        &self,
    ) -> impl Send + Future<Output = anyhow::Result<StakeTableAccounts<T>>> {
        let this = self.clone();
        async move { (*this).get_stake_table_current().await }
    }

    fn get_da_stake_table(
        &self,
        epoch: EpochNumber,
    ) -> impl Send + Future<Output = anyhow::Result<Vec<PeerConfig<T>>>> {
        let this = self.clone();
        async move { (*this).get_da_stake_table(epoch).await }
    }

    fn get_da_stake_table_current(
        &self,
    ) -> impl Send + Future<Output = anyhow::Result<StakeTableWithEpochNumber<T>>> {
        let this = self.clone();
        async move { (*this).get_da_stake_table_current().await }
    }

    fn get_validators(
        &self,
        epoch: EpochNumber,
    ) -> impl Send + Future<Output = anyhow::Result<IndexMap<Address, AuthenticatedValidator<BLSPubKey>>>>
    {
        let this = self.clone();
        async move { (*this).get_validators(epoch).await }
    }

    fn get_block_reward(
        &self,
        epoch: Option<EpochNumber>,
    ) -> impl Send + Future<Output = anyhow::Result<Option<RewardAmount>>> {
        let this = self.clone();
        async move { (*this).get_block_reward(epoch).await }
    }

    fn current_proposal_participation(&self) -> impl Send + Future<Output = HashMap<PubKey, f64>> {
        let this = self.clone();
        async move { (*this).current_proposal_participation().await }
    }

    fn proposal_participation(
        &self,
        epoch: EpochNumber,
    ) -> impl Send + Future<Output = HashMap<PubKey, f64>> {
        let this = self.clone();
        async move { (*this).proposal_participation(epoch).await }
    }

    fn current_vote_participation(&self) -> impl Send + Future<Output = HashMap<PubKey, f64>> {
        let this = self.clone();
        async move { (*this).current_vote_participation().await }
    }

    fn vote_participation(
        &self,
        epoch: EpochNumber,
    ) -> impl Send + Future<Output = HashMap<PubKey, f64>> {
        let this = self.clone();
        async move { (*this).vote_participation(epoch).await }
    }

    fn participation_accounts(
        &self,
        epoch: Option<EpochNumber>,
    ) -> impl Send + Future<Output = ValidatorAccounts> {
        let this = self.clone();
        async move { (*this).participation_accounts(epoch).await }
    }

    fn get_all_validators(
        &self,
        epoch: EpochNumber,
        offset: u64,
        limit: u64,
    ) -> impl Send + Future<Output = anyhow::Result<Vec<RegisteredValidator<BLSPubKey>>>> {
        let this = self.clone();
        async move { (*this).get_all_validators(epoch, offset, limit).await }
    }

    fn stake_table_events(
        &self,
        from_l1_block: u64,
        to_l1_block: u64,
    ) -> impl Send + Future<Output = anyhow::Result<Vec<StakeTableEvent>>> {
        let this = self.clone();
        async move { (*this).stake_table_events(from_l1_block, to_l1_block).await }
    }
}

/// Data source for pruning state: the oldest retained block and leaf.
///
/// SQL backends return the actual oldest entry; the filesystem backend always returns `None`
/// since it does not prune.
pub(crate) trait PruningDataSource {
    /// Get the oldest block in storage, or `None` if empty or unsupported.
    fn get_oldest_block(
        &self,
    ) -> impl Send + Future<Output = anyhow::Result<Option<BlockQueryData<SeqTypes>>>>;

    /// Get the oldest leaf in storage, or `None` if empty or unsupported.
    fn get_oldest_leaf(
        &self,
    ) -> impl Send + Future<Output = anyhow::Result<Option<LeafQueryData<SeqTypes>>>>;
}

#[cfg(test)]
mod test {
    use hotshot_contract_adapter::stake_table::SlhDsaKeyBytes;
    use hotshot_types::{
        addr::NetAddr, light_client::StateKeyPair, slh_dsa::SlhDsaPubKey,
        traits::signature_key::SignatureKey as _, x25519,
    };
    use tagged_base64::TaggedBase64;

    use super::*;

    #[test]
    fn test_node_public_keys_serialize_like_stake_table() {
        let account = Address::random();
        let consensus_key = BLSPubKey::generated_from_seed_indexed([1; 32], 0).0;
        let state_ver_key = StateKeyPair::generate_from_seed_indexed([2; 32], 0).ver_key();
        let x25519_key = x25519::Keypair::generated_from_seed_indexed([3; 32], 0)
            .unwrap()
            .public_key();
        let p2p_addr: NetAddr = "node.example.com:9977".parse().unwrap();
        let slh_dsa_key = [4; 32];

        let validator = serde_json::to_value(RegisteredValidator::<BLSPubKey> {
            account,
            stake_table_key: Some(consensus_key),
            state_ver_key: Some(state_ver_key.clone()),
            stake: U256::from(1u64),
            commission: 0,
            delegators: HashMap::new(),
            authenticated: true,
            x25519_key: Some(x25519_key),
            p2p_addr: Some(p2p_addr.clone()),
            slh_dsa_key: Some(SlhDsaKeyBytes::from(slh_dsa_key)),
        })
        .unwrap();

        let keys = serde_json::to_value(NodePublicKeys {
            eth_account: Some(account),
            consensus_key: consensus_key.into(),
            state_ver_key,
            x25519_key: Some(x25519_key),
            p2p_addr: Some(p2p_addr),
            slh_dsa_key: Some(SlhDsaPubKey::try_from(&slh_dsa_key[..]).unwrap()),
        })
        .unwrap();

        assert_eq!(keys["eth_account"], validator["account"]);
        assert_eq!(keys["consensus_key"], validator["stake_table_key"]);
        assert_eq!(keys["state_ver_key"], validator["state_ver_key"]);
        assert_eq!(keys["x25519_key"], x25519_key.to_string());
        assert_eq!(keys["p2p_addr"], validator["p2p_addr"]);
        assert_eq!(keys["p2p_addr"], "node.example.com:9977");

        // The SLH-DSA key is the exception: tagged here, `0x` hex in the validator record. Both
        // decode to the same bytes.
        let tagged = TaggedBase64::parse(keys["slh_dsa_key"].as_str().unwrap()).unwrap();
        assert_eq!(tagged.tag(), SlhDsaPubKey::TAG);
        assert_eq!(tagged.value(), slh_dsa_key);
        let hex = validator["slh_dsa_key"].as_str().unwrap();
        let hex = hex.strip_prefix("0x").expect("0x-prefixed hex");
        assert_eq!(alloy::hex::decode(hex).unwrap(), slh_dsa_key);
    }

    #[test]
    fn sql_storage_keeps_light_client_in_postgres() {
        use clap::Parser as _;

        let mut opt = persistence::sql::Options::try_parse_from([
            "espresso-node",
            "--host",
            "db.example",
            "--port",
            "6543",
            "--database",
            "espresso",
        ])
        .unwrap();
        // The parsed default follows ESPRESSO_NODE_EMBEDDED_DB, not this test.
        opt.embedded_db = false;
        let opt = persistence::sql::postgres::Options::try_from(opt).unwrap();
        let LightClientDbOptions::Postgres(lc) = opt.light_client_db(&Query::default()).unwrap()
        else {
            panic!("expected the light client in Postgres");
        };
        assert_eq!(lc.connect.get_host(), "db.example");
        assert_eq!(lc.connect.get_port(), 6543);
        assert_eq!(lc.connect.get_database(), Some("espresso"));
    }
}

#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use espresso_types::BlockMerkleTree;
    use hotshot_query_service::{
        data_source::storage::{
            AvailabilityStorage, NodeStorage, UpdateAvailabilityStorage,
            pruning::{PrunedHeightDataSource, StrippedHeight},
            sql::StorageConnectionType,
        },
        merklized_state::{
            MerklizedStateDataSource, MerklizedStateHeightPersistence, UpdateStateData,
        },
    };
    use jf_merkle_tree_compat::MerkleTreeScheme as _;

    use super::{super::Options, *};
    use crate::persistence::sql::Options as SqlOptions;

    #[async_trait]
    pub trait TestableSequencerDataSource: SequencerDataSource {
        type Storage: Sync;

        async fn create_storage() -> Self::Storage;
        fn persistence_options(storage: &Self::Storage) -> Self::Options;
        fn leaf_only_ds_options(
            _storage: &Self::Storage,
            _opt: Options,
        ) -> anyhow::Result<Options> {
            anyhow::bail!("not supported")
        }
        fn options(storage: &Self::Storage, opt: Options) -> Options;
    }

    /// A [`TestableSequencerDataSource`] on a SQL database, with the direct access to its rows
    /// that some tests need to set up or inspect a node's state.
    #[async_trait]
    pub trait TestableSqlDataSource:
        TestableSequencerDataSource<Storage: Send>
        + Clone
        + Send
        + Sync
        + 'static
        + MerklizedStateDataSource<SeqTypes, BlockMerkleTree, { BlockMerkleTree::ARITY }>
        + MerklizedStateHeightPersistence
        + PrunedHeightDataSource
        + for<'a> VersionedDataSource<
            ReadOnly<'a>: AvailabilityStorage<SeqTypes> + NodeStorage<SeqTypes>,
            Transaction<'a>: UpdateAvailabilityStorage<SeqTypes>
                                 + UpdateStateData<
                SeqTypes,
                BlockMerkleTree,
                { BlockMerkleTree::ARITY },
            >,
        >
    {
        /// A connection to the database, outside any node.
        type SqlStorage: Send + Sync;

        fn tmp_options(storage: &Self::Storage) -> SqlOptions;
        fn sql_persistence_options(opt: SqlOptions) -> Self::Options;
        async fn connect(
            opt: &SqlOptions,
            connection_type: StorageConnectionType,
        ) -> anyhow::Result<Self::SqlStorage>;

        /// A data source on `storage` with `provider` that fetches only what is asked for, with
        /// neither proactive fetching nor the aggregator running.
        async fn on_request_data_source(
            storage: &Self::Storage,
            provider: super::Provider,
        ) -> anyhow::Result<Self>;

        async fn prune_state_below(
            ds: &Self,
            height: u64,
            cfg: &hotshot_query_service::data_source::storage::pruning::PrunerCfg,
        ) -> anyhow::Result<()>;

        /// The number of blocks in availability storage.
        async fn local_block_height(db: &Self::SqlStorage) -> anyhow::Result<u64>;

        /// The state pruned height, then the state head.
        async fn state_heights(db: &Self::SqlStorage) -> anyhow::Result<(Option<u64>, u64)>;

        /// The height the state loop recorded as its start, if it started from a boundary.
        async fn state_start_height(db: &Self::SqlStorage) -> anyhow::Result<Option<u64>>;

        /// The lowest height with a block tree node, which is the first snapshot the state loop
        /// stored.
        async fn lowest_block_tree_node(db: &Self::SqlStorage) -> anyhow::Result<u64>;

        async fn insert_leaf(
            db: &Self::SqlStorage,
            leaf: &LeafQueryData<SeqTypes>,
        ) -> anyhow::Result<()>;

        async fn set_last_state_height(db: &Self::SqlStorage, height: u64) -> anyhow::Result<()>;

        /// Stamp the state pruned height without pruning anything.
        async fn stamp_state_pruned_height(
            db: &Self::SqlStorage,
            height: u64,
        ) -> anyhow::Result<()>;

        /// Record that signatures are deleted without deleting any.
        async fn set_stripped_height(
            db: &Self::SqlStorage,
            stripped: StrippedHeight,
        ) -> anyhow::Result<()>;

        /// Delete the signatures of every completed epoch, as the stripping task does when it retains
        /// none.
        async fn strip_signatures(db: &Self::SqlStorage, epoch_height: u64) -> anyhow::Result<()>;

        /// Prune consensus data to `pruned` as a pruner batch would, stamping the data pruned
        /// height and then deleting the height-keyed rows `delete_batch` deletes.
        async fn prune_data_to(db: &Self::SqlStorage, pruned: u64) -> anyhow::Result<()>;

        /// Delete consensus data above `from` up to and including `to` without moving the data
        /// pruned height, as if the node had never had it.
        async fn delete_data_between(
            db: &Self::SqlStorage,
            from: u64,
            to: u64,
        ) -> anyhow::Result<()>;

        /// The number of stored leaves at or below `height`.
        async fn count_leaves_up_to(db: &Self::SqlStorage, height: u64) -> anyhow::Result<i64>;

        /// The data pruned height, then the lowest stored leaf above genesis.
        async fn data_heights(db: &Self::SqlStorage) -> anyhow::Result<(Option<u64>, Option<u64>)>;

        /// Record a deferred migration, as the migration runner does when it starts one.
        async fn insert_deferred_migration(
            db: &Self::SqlStorage,
            migration: DeferredMigration,
        ) -> anyhow::Result<()>;

        async fn reconstruct_state(
            db: &Self::SqlStorage,
            instance: &NodeState,
            from_height: u64,
            to_view: ViewNumber,
            fee_accounts: &[FeeAccount],
            reward_accounts: &[RewardAccountV2],
        ) -> anyhow::Result<(espresso_types::ValidatedState, Leaf2)>;
    }

    /// A row of the `deferred_migrations` table.
    pub struct DeferredMigration {
        pub name: &'static str,
        pub started_at: chrono::DateTime<chrono::Utc>,
        pub completed_at: Option<chrono::DateTime<chrono::Utc>>,
        pub last_offset: Option<i64>,
    }
}
