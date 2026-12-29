#[cfg(feature = "node")]
use std::time::Duration;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use alloy::primitives::Address;
#[cfg(feature = "node")]
use alloy::{eips::BlockId, primitives::U256};
use anyhow::{Context, bail};
use async_lock::Mutex;
use async_trait::async_trait;
#[cfg(feature = "node")]
use hotshot_contract_adapter::sol_types::{LightClientV3, StakeTableV3};
use hotshot_types::{
    HotShotConfig,
    data::EpochNumber,
    drb::DrbResult,
    epoch_membership::EpochMembershipCoordinator,
    signature_key::BLSPubKey,
    traits::{signature_key::SchemeId, states::InstanceState},
};
use moka::future::Cache;
use vbs::version::Version;

use super::{
    SeqTypes, UpgradeType, ViewBasedUpgrade,
    state::ValidatedState,
    traits::{EventsPersistenceRead, MembershipPersistence, StakeTuple},
    v0_1::NoStorage,
    v0_3::{EventKey, IndexedStake, StakeTableEvent},
};
#[cfg(feature = "node")]
use crate::v0::L1Client;
use crate::{
    AuthenticatedValidatorMap, Header, RegisteredValidatorMap,
    v0::{
        GenesisHeader, L1BlockInfo, Timestamp, Upgrade, UpgradeMode,
        impls::{StakeTableHash, fetch_and_calculate_block_reward, reward::EpochRewardsCalculator},
        traits::StateCatchup,
        v0_3::ChainConfig,
    },
    v0_3::{RegisteredValidator, RewardAmount},
};

/// Represents the immutable state of a node.
///
/// For mutable state, use `ValidatedState`.
#[derive(derive_more::Debug, Clone)]
pub struct NodeState {
    pub node_id: u64,
    pub chain_config: ChainConfig,
    #[cfg(feature = "node")]
    pub l1_client: L1Client,
    #[debug("{}", state_catchup.name())]
    pub state_catchup: Arc<dyn StateCatchup>,
    pub genesis_header: GenesisHeader,
    pub genesis_state: ValidatedState,
    pub genesis_chain_config: ChainConfig,
    pub l1_genesis: Option<L1BlockInfo>,
    #[debug(skip)]
    pub coordinator: EpochMembershipCoordinator<SeqTypes>,
    pub epoch_height: Option<u64>,
    pub genesis_version: Version,
    pub epoch_start_block: u64,

    // some address are fetched from the stake table contract,
    // but we can cache them for the duration of the program since we do not expect this to ever change
    pub light_client_contract_address: Cache<(), Address>,
    pub token_contract_address: Cache<(), Address>,
    pub finalized_hotshot_height: Cache<(), u64>,

    /// Map containing all planned and executed upgrades.
    ///
    /// Currently, only one upgrade can be executed at a time.
    /// For multiple upgrades, the node needs to be restarted after each upgrade.
    ///
    /// This field serves as a record for planned and past upgrades,
    /// listed in the genesis TOML file. It will be very useful if multiple upgrades
    /// are supported in the future.
    pub upgrades: BTreeMap<Version, Upgrade>,
    /// Current version of the sequencer.
    ///
    /// This version is checked to determine if an upgrade is planned,
    /// and which version variant for versioned types
    /// to use in functions such as genesis.
    /// (example: genesis returns V2 Header if version is 0.2)
    pub current_version: Version,
    #[debug(skip)]
    pub epoch_rewards_calculator: Arc<Mutex<EpochRewardsCalculator>>,
}

impl NodeState {
    pub async fn block_reward(&self, epoch: EpochNumber) -> anyhow::Result<RewardAmount> {
        fetch_and_calculate_block_reward(self.coordinator.clone(), epoch).await
    }

    pub async fn fixed_block_reward(&self) -> anyhow::Result<RewardAmount> {
        self.coordinator
            .membership()
            .fixed_block_reward()
            .context("fixed block reward not found")
    }

    #[cfg(feature = "node")]
    pub async fn light_client_contract_address(&self) -> anyhow::Result<Address> {
        match self.light_client_contract_address.get(&()).await {
            Some(address) => Ok(address),
            None => {
                let stake_table_address = self
                    .chain_config
                    .stake_table_contract
                    .context("No stake table contract in chain config")?;

                let stake_table =
                    StakeTableV3::new(stake_table_address, self.l1_client.provider.clone());
                let light_client_contract_address = stake_table.lightClient().call().await?;

                self.light_client_contract_address
                    .insert((), light_client_contract_address)
                    .await;

                Ok(light_client_contract_address)
            },
        }
    }

    #[cfg(feature = "node")]
    pub async fn token_contract_address(&self) -> anyhow::Result<Address> {
        match self.token_contract_address.get(&()).await {
            Some(address) => Ok(address),
            None => {
                let stake_table_address = self
                    .chain_config
                    .stake_table_contract
                    .context("No stake table contract in chain config")?;

                let stake_table =
                    StakeTableV3::new(stake_table_address, self.l1_client.provider.clone());
                let token_contract_address = stake_table.token().call().await?;

                self.token_contract_address
                    .insert((), token_contract_address)
                    .await;

                Ok(token_contract_address)
            },
        }
    }

    #[cfg(feature = "node")]
    pub async fn finalized_hotshot_height(&self) -> anyhow::Result<u64> {
        match self.finalized_hotshot_height.get(&()).await {
            Some(block) => Ok(block),
            None => {
                let light_client_contract_address = self.light_client_contract_address().await?;

                let light_client_contract = LightClientV3::new(
                    light_client_contract_address,
                    self.l1_client.provider.clone(),
                );

                let finalized_hotshot_height = light_client_contract
                    .finalizedState()
                    .call()
                    .await?
                    .blockHeight;

                self.finalized_hotshot_height
                    .insert((), finalized_hotshot_height)
                    .await;

                Ok(finalized_hotshot_height)
            },
        }
    }

    /// The oldest HotShot block height the light client contract still holds a commitment for, or
    /// `None` when L1 finality or the contract's history is unreadable. `Some(0)` means it still
    /// vouches for genesis. Never decreases for a given contract.
    ///
    /// The window is set by prover cadence, not `stateHistoryRetentionPeriod`: one entry is evicted
    /// per update, so it can reach far further back than that setting suggests.
    #[cfg(feature = "node")]
    pub async fn light_client_history_start(&self) -> anyhow::Result<Option<u64>> {
        let Some(finalized) = self.l1_client.snapshot().await.finalized else {
            return Ok(None);
        };
        // One block for all three reads. By number, not hash: hash is EIP-1898, which some
        // providers reject, and a finalized block cannot reorg.
        let block = BlockId::number(finalized.number);
        let light_client_contract = LightClientV3::new(
            self.light_client_contract_address().await?,
            self.l1_client.provider.clone(),
        );
        let count = light_client_contract
            .getStateHistoryCount()
            .block(block)
            .call()
            .await?;
        let first = light_client_contract
            .stateHistoryFirstIndex()
            .block(block)
            .call()
            .await?;
        // The length counts zeroed tombstones, so only `first >= count` means nothing live. Only a
        // mock that resets the history without the index gets here; reading `first` would revert.
        if U256::from(first) >= count {
            return Ok(None);
        }
        Ok(Some(
            light_client_contract
                .stateHistoryCommitments(U256::from(first))
                .block(block)
                .call()
                .await?
                .hotShotBlockHeight,
        ))
    }
}

#[async_trait]
impl MembershipPersistence for NoStorage {
    async fn load_stake(&self, _epoch: EpochNumber) -> anyhow::Result<Option<StakeTuple>> {
        Ok(None)
    }

    async fn load_latest_stake(&self, _limit: u64) -> anyhow::Result<Option<Vec<IndexedStake>>> {
        Ok(None)
    }

    async fn stored_stake_epochs(&self) -> anyhow::Result<BTreeSet<EpochNumber>> {
        Ok(BTreeSet::new())
    }

    async fn load_drb_result(&self, _epoch: EpochNumber) -> anyhow::Result<Option<DrbResult>> {
        Ok(None)
    }

    async fn load_epoch_root(&self, _epoch: EpochNumber) -> anyhow::Result<Option<Header>> {
        Ok(None)
    }

    async fn store_epoch_root(
        &self,
        _epoch: EpochNumber,
        _block_header: Header,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn store_stake(
        &self,
        _epoch: EpochNumber,
        _stake: AuthenticatedValidatorMap,
        _block_reward: Option<RewardAmount>,
        _stake_table_hash: Option<StakeTableHash>,
        _scheme: SchemeId,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn store_events(
        &self,
        _l1_finalized: u64,
        _events: Vec<(EventKey, StakeTableEvent)>,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn load_events(
        &self,
        _from_l1_block: u64,
        _l1_block: u64,
    ) -> anyhow::Result<(
        Option<EventsPersistenceRead>,
        Vec<(EventKey, StakeTableEvent)>,
    )> {
        bail!("unimplemented")
    }

    async fn delete_stake_tables(&self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn store_all_validators(
        &self,
        _epoch: EpochNumber,
        _all_validators: RegisteredValidatorMap,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn load_all_validators(
        &self,
        _epoch: EpochNumber,
        _offset: u64,
        _limit: u64,
    ) -> anyhow::Result<Vec<RegisteredValidator<BLSPubKey>>> {
        bail!("unimplemented")
    }
}

impl NodeState {
    #[cfg(feature = "node")]
    pub fn new(
        node_id: u64,
        chain_config: ChainConfig,
        l1_client: L1Client,
        catchup: impl StateCatchup + 'static,
        current_version: Version,
        coordinator: EpochMembershipCoordinator<SeqTypes>,
        genesis_version: Version,
    ) -> Self {
        Self {
            node_id,
            chain_config,
            genesis_chain_config: chain_config,
            l1_client,
            state_catchup: Arc::new(catchup),
            genesis_header: GenesisHeader {
                timestamp: Default::default(),
                chain_config,
            },
            genesis_state: ValidatedState {
                chain_config: chain_config.into(),
                ..Default::default()
            },
            l1_genesis: None,
            upgrades: Default::default(),
            current_version,
            epoch_height: None,
            coordinator,
            genesis_version,
            epoch_start_block: 0,
            epoch_rewards_calculator: Arc::new(Mutex::new(EpochRewardsCalculator::default())),
            light_client_contract_address: Cache::builder().max_capacity(1).build(),
            token_contract_address: Cache::builder().max_capacity(1).build(),
            finalized_hotshot_height: if cfg!(any(test, feature = "testing")) {
                Cache::builder()
                    .max_capacity(1)
                    .time_to_live(Duration::from_secs(1))
                    .build()
            } else {
                Cache::builder()
                    .max_capacity(1)
                    .time_to_live(Duration::from_secs(30))
                    .build()
            },
        }
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn mock() -> Self {
        use hotshot_example_types::storage_types::TestStorage;
        use versions::NEW_PROTOCOL_VERSION;

        use crate::{EpochCommittees, v0_3::Fetcher};

        let chain_config = ChainConfig::default();
        let l1 = L1Client::new(vec!["http://localhost:3331".parse().unwrap()])
            .expect("Failed to create L1 client");

        let membership = EpochCommittees::new(
            vec![],
            Default::default(),
            None,
            Fetcher::mock(),
            0,
            EpochNumber::genesis(),
        )
        .expect("genesis without duplicate keys");

        let storage = TestStorage::default();
        let coordinator = EpochMembershipCoordinator::new(
            membership,
            std::num::NonZeroU64::new(100).unwrap(),
            &storage,
        );
        Self::new(
            0,
            chain_config,
            l1,
            Arc::new(mock::MockStateCatchup::default()),
            NEW_PROTOCOL_VERSION,
            coordinator,
            NEW_PROTOCOL_VERSION,
        )
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn mock_v2() -> Self {
        use hotshot_example_types::storage_types::TestStorage;
        use versions::version;

        use crate::{EpochCommittees, v0_3::Fetcher};

        let chain_config = ChainConfig::default();
        let l1 = L1Client::new(vec!["http://localhost:3331".parse().unwrap()])
            .expect("Failed to create L1 client");

        let membership = EpochCommittees::new(
            vec![],
            Default::default(),
            None,
            Fetcher::mock(),
            0,
            EpochNumber::genesis(),
        )
        .expect("genesis without duplicate keys");
        let storage = TestStorage::default();
        let coordinator = EpochMembershipCoordinator::new(
            membership,
            std::num::NonZeroU64::new(100).unwrap(),
            &storage,
        );

        Self::new(
            0,
            chain_config,
            l1,
            Arc::new(mock::MockStateCatchup::default()),
            version(0, 2),
            coordinator,
            version(0, 2),
        )
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn mock_v3() -> Self {
        use hotshot_example_types::storage_types::TestStorage;
        use versions::version;

        use crate::{EpochCommittees, v0_3::Fetcher};
        let l1 = L1Client::new(vec!["http://localhost:3331".parse().unwrap()])
            .expect("Failed to create L1 client");

        let membership = EpochCommittees::new(
            vec![],
            Default::default(),
            None,
            Fetcher::mock(),
            0,
            EpochNumber::genesis(),
        )
        .expect("genesis without duplicate keys");

        let storage = TestStorage::default();
        let coordinator = EpochMembershipCoordinator::new(
            membership,
            std::num::NonZeroU64::new(100).unwrap(),
            &storage,
        );
        Self::new(
            0,
            ChainConfig::default(),
            l1,
            mock::MockStateCatchup::default(),
            version(0, 3),
            coordinator,
            version(0, 3),
        )
    }

    /// Replace the committee by a single validator, which leads every view.
    #[cfg(any(test, feature = "testing"))]
    pub fn with_mock_validator(mut self, epoch_height: u64) -> Self {
        use alloy::primitives::U256;
        use hotshot_example_types::storage_types::TestStorage;
        use hotshot_types::ValidatorConfig;

        use crate::{EpochCommittees, v0_3::Fetcher};

        let peer = ValidatorConfig::<SeqTypes>::generated_from_seed_indexed(
            [42; 32],
            0,
            U256::from(100),
            true,
        )
        .public_config();
        let membership = EpochCommittees::new(
            vec![peer.clone()],
            vec![peer],
            None,
            Fetcher::mock(),
            epoch_height,
            EpochNumber::genesis(),
        )
        .expect("genesis without duplicate keys");
        self.coordinator = EpochMembershipCoordinator::new(
            membership,
            std::num::NonZeroU64::new(epoch_height).unwrap(),
            &TestStorage::default(),
        );
        self.with_epoch_height(epoch_height)
    }

    #[cfg(feature = "node")]
    pub fn with_l1(mut self, l1_client: L1Client) -> Self {
        self.l1_client = l1_client;
        self
    }

    pub fn with_genesis(mut self, state: ValidatedState) -> Self {
        self.genesis_state = state;
        self
    }

    pub fn with_chain_config(mut self, cfg: ChainConfig) -> Self {
        self.chain_config = cfg;
        self
    }

    pub fn with_upgrades(mut self, upgrades: BTreeMap<Version, Upgrade>) -> Self {
        self.upgrades = upgrades;
        self
    }

    pub fn with_current_version(mut self, version: Version) -> Self {
        self.current_version = version;
        self
    }

    pub fn with_genesis_version(mut self, version: Version) -> Self {
        self.genesis_version = version;
        self
    }

    pub fn with_epoch_height(mut self, epoch_height: u64) -> Self {
        self.epoch_height = Some(epoch_height);
        self
    }

    pub fn with_epoch_start_block(mut self, epoch_start_block: u64) -> Self {
        self.epoch_start_block = epoch_start_block;
        self
    }
}

/// NewType to hold upgrades and some convenience behavior.
pub struct UpgradeMap(pub BTreeMap<Version, Upgrade>);
impl UpgradeMap {
    pub fn chain_config(&self, version: Version) -> Option<ChainConfig> {
        self.0.get(&version)?.upgrade_type.chain_config()
    }
}

impl From<BTreeMap<Version, Upgrade>> for UpgradeMap {
    fn from(inner: BTreeMap<Version, Upgrade>) -> Self {
        Self(inner)
    }
}

// This allows us to turn on `Default` on InstanceState trait
// which is used in `HotShot` by `TestBuilderImplementation`.
#[cfg(any(test, feature = "testing"))]
impl Default for NodeState {
    fn default() -> Self {
        use hotshot_example_types::storage_types::TestStorage;
        use versions::version;

        use crate::{EpochCommittees, v0_3::Fetcher};

        let chain_config = ChainConfig::default();
        let l1 = L1Client::new(vec!["http://localhost:3331".parse().unwrap()])
            .expect("Failed to create L1 client");

        let membership = EpochCommittees::new(
            vec![],
            Default::default(),
            None,
            Fetcher::mock(),
            0,
            EpochNumber::genesis(),
        )
        .expect("genesis without duplicate keys");
        let storage = TestStorage::default();
        let coordinator = EpochMembershipCoordinator::new(
            membership,
            std::num::NonZeroU64::new(100).unwrap(),
            &storage,
        );

        Self::new(
            1u64,
            chain_config,
            l1,
            Arc::new(mock::MockStateCatchup::default()),
            version(0, 1),
            coordinator,
            version(0, 1),
        )
    }
}

impl InstanceState for NodeState {}

impl Upgrade {
    pub fn set_hotshot_config_parameters(&self, config: &mut HotShotConfig<SeqTypes>) {
        match &self.mode {
            UpgradeMode::View(v) => {
                config.start_proposing_view = v.start_proposing_view;
                config.stop_proposing_view = v.stop_proposing_view;
                config.start_voting_view = v.start_voting_view.unwrap_or(0);
                config.stop_voting_view = v.stop_voting_view.unwrap_or(u64::MAX);
                config.start_proposing_time = 0;
                config.stop_proposing_time = u64::MAX;
                config.start_voting_time = 0;
                config.stop_voting_time = u64::MAX;
            },
            UpgradeMode::Time(t) => {
                config.start_proposing_time = t.start_proposing_time.unix_timestamp();
                config.stop_proposing_time = t.stop_proposing_time.unix_timestamp();
                config.start_voting_time = t.start_voting_time.unwrap_or_default().unix_timestamp();
                config.stop_voting_time = t
                    .stop_voting_time
                    .unwrap_or(Timestamp::max())
                    .unix_timestamp();
                config.start_proposing_view = 0;
                config.stop_proposing_view = u64::MAX;
                config.start_voting_view = 0;
                config.stop_voting_view = u64::MAX;
            },
        }
    }
    pub fn pos_view_based(address: Address) -> Upgrade {
        let chain_config = ChainConfig {
            base_fee: 0.into(),
            stake_table_contract: Some(address),
            ..Default::default()
        };

        let mode = UpgradeMode::View(ViewBasedUpgrade {
            start_voting_view: None,
            stop_voting_view: None,
            start_proposing_view: 200,
            stop_proposing_view: 1000,
        });

        let upgrade_type = UpgradeType::Epoch { chain_config };
        Upgrade { mode, upgrade_type }
    }

    pub fn large_block_view_based(address: Address) -> Upgrade {
        let chain_config = ChainConfig {
            base_fee: 0.into(),
            stake_table_contract: Some(address),
            max_block_size: (10 * 1024 * 1024).into(),
            ..Default::default()
        };

        let mode = UpgradeMode::View(ViewBasedUpgrade {
            start_voting_view: None,
            stop_voting_view: None,
            start_proposing_view: 200,
            stop_proposing_view: 1000,
        });

        let upgrade_type = UpgradeType::LargeBlock { chain_config };
        Upgrade { mode, upgrade_type }
    }
}

#[cfg(any(test, feature = "testing"))]
pub mod mock {
    use std::{
        collections::HashMap,
        sync::{
            Mutex as StdMutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use anyhow::Context;
    use async_trait::async_trait;
    use committable::Commitment;
    use hotshot_types::{
        data::ViewNumber, simple_certificate::LightClientStateUpdateCertificateV2,
    };
    use jf_merkle_tree_compat::{ForgetableMerkleTreeScheme, MerkleTreeScheme};

    use super::*;
    use crate::{
        BackoffParams, BlockMerkleCommitment, BlockMerkleTree, FeeAccount, FeeAccountProof,
        FeeMerkleCommitment, LcContractFinalizedState, Leaf2, retain_accounts,
        v0_3::{RewardAccountProofV1, RewardAccountV1, RewardMerkleCommitmentV1},
        v0_4::{PermittedRewardMerkleTreeV2, RewardAccountV2, RewardMerkleCommitmentV2},
    };

    #[derive(Debug, Clone, Default)]
    pub struct MockStateCatchup {
        backoff: BackoffParams,
        state: HashMap<ViewNumber, Arc<ValidatedState>>,
        delay: std::time::Duration,
        /// Headers served to the proven-header and anchor requests, by height.
        headers: BTreeMap<u64, Header>,
        /// Calls of `try_fetch_proven_header` that fail before the first success.
        failing_header_calls: usize,
        /// Calls made to `try_fetch_proven_header`.
        proven_header_calls: Arc<AtomicUsize>,
        /// The `retry` argument of each call to `try_fetch_proven_header`, in call order.
        proven_header_retries: Arc<StdMutex<Vec<usize>>>,
        /// Heights whose `try_fetch_proven_header` calls fail.
        unavailable_heights: Arc<StdMutex<BTreeSet<u64>>>,
        /// Calls of `try_fetch_lc_contract_block_merkle_root` that fail before the first success.
        failing_anchor_calls: usize,
        /// Calls made to `try_fetch_lc_contract_block_merkle_root`.
        anchor_calls: Arc<AtomicUsize>,
    }

    impl FromIterator<(ViewNumber, Arc<ValidatedState>)> for MockStateCatchup {
        fn from_iter<I: IntoIterator<Item = (ViewNumber, Arc<ValidatedState>)>>(iter: I) -> Self {
            Self {
                state: iter.into_iter().collect(),
                ..Default::default()
            }
        }
    }

    impl MockStateCatchup {
        pub fn with_delay(mut self, delay: std::time::Duration) -> Self {
            self.delay = delay;
            self
        }

        /// Serves the proven-header and anchor requests from `headers`, keyed by height; the root
        /// answer is the block Merkle root of the header at `lc_contract_state.height`.
        pub fn with_headers(mut self, headers: impl IntoIterator<Item = Header>) -> Self {
            self.headers = headers
                .into_iter()
                .map(|header| (header.height(), header))
                .collect();
            self
        }

        /// Fails the first `calls` calls of `try_fetch_proven_header`; the root request never fails.
        pub fn with_failing_header_calls(mut self, calls: usize) -> Self {
            self.failing_header_calls = calls;
            self
        }

        /// Fails the first `calls` calls of `try_fetch_lc_contract_block_merkle_root`.
        pub fn with_failing_anchor_calls(mut self, calls: usize) -> Self {
            self.failing_anchor_calls = calls;
            self
        }

        /// Makes `try_fetch_proven_header` fail at exactly `heights` from now on; shared by clones.
        pub fn set_unavailable_heights(&self, heights: impl IntoIterator<Item = u64>) {
            *self.unavailable_heights.lock().unwrap() = heights.into_iter().collect();
        }

        /// Calls made to `try_fetch_lc_contract_block_merkle_root` so far.
        pub fn anchor_calls(&self) -> usize {
            self.anchor_calls.load(Ordering::SeqCst)
        }

        /// Calls made to `try_fetch_proven_header` so far.
        pub fn proven_header_calls(&self) -> usize {
            self.proven_header_calls.load(Ordering::SeqCst)
        }

        /// The `retry` argument of each call to `try_fetch_proven_header` so far, in call order.
        pub fn proven_header_retries(&self) -> Vec<usize> {
            self.proven_header_retries.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl StateCatchup for MockStateCatchup {
        async fn try_fetch_leaf(
            &self,
            _retry: usize,
            _coordinator: EpochMembershipCoordinator<SeqTypes>,
            _height: u64,
        ) -> anyhow::Result<Leaf2> {
            Err(anyhow::anyhow!("todo"))
        }

        async fn try_fetch_accounts(
            &self,
            _retry: usize,
            _instance: &NodeState,
            _height: u64,
            view: ViewNumber,
            fee_merkle_tree_root: FeeMerkleCommitment,
            accounts: &[FeeAccount],
        ) -> anyhow::Result<Vec<FeeAccountProof>> {
            tokio::time::sleep(self.delay).await;

            let src = &self.state[&view].fee_merkle_tree;
            assert_eq!(src.commitment(), fee_merkle_tree_root);

            tracing::info!("catchup: fetching accounts {accounts:?} for view {view}");
            let tree = retain_accounts(src, accounts.iter().copied())
                .with_context(|| "failed to retain accounts")?;

            // Verify the proofs
            let mut proofs = Vec::new();
            for account in accounts {
                let (proof, _) = FeeAccountProof::prove(&tree, (*account).into())
                    .context(format!("response missing fee account {account}"))?;
                proof.verify(&fee_merkle_tree_root).context(format!(
                    "invalid proof for fee account {account}, root: {fee_merkle_tree_root}"
                ))?;
                proofs.push(proof);
            }

            Ok(proofs)
        }

        async fn try_remember_blocks_merkle_tree(
            &self,
            _retry: usize,
            _instance: &NodeState,
            _height: u64,
            view: ViewNumber,
            mt: &mut BlockMerkleTree,
        ) -> anyhow::Result<()> {
            tokio::time::sleep(self.delay).await;

            tracing::info!("catchup: fetching frontier for view {view}");
            let src = &self.state[&view].block_merkle_tree;

            assert_eq!(src.commitment(), mt.commitment());
            assert!(
                src.num_leaves() > 0,
                "catchup should not be triggered when blocks tree is empty"
            );

            let index = src.num_leaves() - 1;
            let (elem, proof) = src.lookup(index).expect_ok().unwrap();
            mt.remember(index, elem, proof.clone())
                .expect("Proof verifies");

            Ok(())
        }

        async fn try_fetch_chain_config(
            &self,
            _retry: usize,
            _commitment: Commitment<ChainConfig>,
        ) -> anyhow::Result<ChainConfig> {
            tokio::time::sleep(self.delay).await;

            Ok(ChainConfig::default())
        }

        async fn try_fetch_reward_merkle_tree_v2(
            &self,
            _retry: usize,
            _height: u64,
            _view: ViewNumber,
            _reward_merkle_tree_root: RewardMerkleCommitmentV2,
            _accounts: Arc<Vec<RewardAccountV2>>,
        ) -> anyhow::Result<PermittedRewardMerkleTreeV2> {
            anyhow::bail!("unimplemented")
        }

        async fn try_fetch_reward_accounts_v1(
            &self,
            _retry: usize,
            _instance: &NodeState,
            _height: u64,
            _view: ViewNumber,
            _reward_merkle_tree_root: RewardMerkleCommitmentV1,
            _accounts: &[RewardAccountV1],
        ) -> anyhow::Result<Vec<RewardAccountProofV1>> {
            anyhow::bail!("unimplemented")
        }

        async fn try_fetch_state_cert(
            &self,
            _retry: usize,
            _epoch: u64,
        ) -> anyhow::Result<LightClientStateUpdateCertificateV2<SeqTypes>> {
            anyhow::bail!("unimplemented")
        }

        fn backoff(&self) -> &BackoffParams {
            &self.backoff
        }

        fn name(&self) -> String {
            "MockStateCatchup".into()
        }

        fn is_local(&self) -> bool {
            true
        }

        async fn try_fetch_lc_contract_block_merkle_root(
            &self,
            _retry: usize,
            lc_contract_state: &LcContractFinalizedState,
        ) -> anyhow::Result<BlockMerkleCommitment> {
            let call = self.anchor_calls.fetch_add(1, Ordering::SeqCst);
            anyhow::ensure!(
                call >= self.failing_anchor_calls,
                "anchor call {call} fails"
            );
            let header = self
                .headers
                .get(&lc_contract_state.height)
                .context("no header at the LC contract height")?;
            lc_contract_state.verify_header(header)
        }

        async fn try_fetch_proven_header(
            &self,
            retry: usize,
            root_height: u64,
            root: BlockMerkleCommitment,
            height: u64,
        ) -> anyhow::Result<Header> {
            self.proven_header_retries.lock().unwrap().push(retry);
            let root_header = self
                .headers
                .get(&root_height)
                .with_context(|| format!("no header at root height {root_height}"))?;
            anyhow::ensure!(
                root == root_header.block_merkle_tree_root(),
                "root is not the block Merkle root of the header at height {root_height}"
            );
            let call = self.proven_header_calls.fetch_add(1, Ordering::SeqCst);
            anyhow::ensure!(
                call >= self.failing_header_calls,
                "header call {call} fails"
            );
            anyhow::ensure!(
                !self.unavailable_heights.lock().unwrap().contains(&height),
                "no proof at height {height}"
            );
            self.headers
                .get(&height)
                .cloned()
                .with_context(|| format!("no header at height {height}"))
        }
    }
}
