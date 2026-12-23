use std::{
    collections::HashMap,
    pin::Pin,
    sync::{Arc, OnceLock},
    time::Duration,
};

use ::light_client::{
    LightClient, LightClientMetrics,
    client::{FallbackClient, QueryServiceClient},
    state::{Genesis, LightClientOptions},
    storage::LightClientDbOptions,
};
use alloy::primitives::U256;
use anyhow::{Context, bail, ensure};
use async_once_cell::Lazy;
use async_trait::async_trait;
use committable::Commitment;
use data_source::{
    CatchupDataSource, RequestResponseDataSource, StakeTableAccounts, StakeTableDataSource,
    StateCertDataSource, StateCertFetchingDataSource, SubmitDataSource,
};
use derivative::Derivative;
use espresso_api::{
    error::SubmitError,
    v1::{
        database::{MigrationStatus, TableSize},
        node::StakeTableWithEpochNumber,
        status::NodePublicKeys,
    },
};
use espresso_types::{
    AccountQueryData, AuthenticatedValidatorMap, BlockMerkleTree, ChainId, FeeAccount,
    FeeMerkleTree, Leaf2, NodeState, PubKey, Transaction, ValidatorAccounts,
    config::PublicNetworkConfig,
    retain_accounts,
    traits::{EventsPersistenceRead, MembershipPersistence},
    v0::traits::{SequencerPersistence, StateCatchup, StateCertPersistence},
    v0_3::{
        ChainConfig, RegisteredValidator, RewardAccountQueryDataV1, RewardAccountV1, RewardAmount,
        RewardMerkleTreeV1, StakeTableEvent,
    },
    v0_4::{
        PermittedRewardMerkleTreeV2, RewardAccountQueryDataV2, RewardAccountV2, RewardMerkleTreeV2,
    },
};
use futures::future::{BoxFuture, Future, FutureExt};
use hotshot_contract_adapter::sol_types::EspToken;
use hotshot_metrics::Metrics;
use hotshot_query_service::{
    availability::VidCommonQueryData,
    data_source::ExtensibleDataSource,
    fetching::{self, Provider},
};
use hotshot_types::{
    PeerConfig,
    data::{EpochNumber, VidCommitment, VidCommon, VidShare, ViewNumber},
    light_client::LCV3StateSignatureRequestBody,
    network::NetworkConfig,
    signature_key::BLSPubKey,
    simple_certificate::LightClientStateUpdateCertificateV2,
    stake_table::HSStakeTable,
    traits::{
        election::{GenesisStakeTables, Membership, MembershipSnapshot},
        signature_key::SchemeId,
    },
    utils::epoch_from_block_number,
    vid::avidm::{AvidMScheme, init_avidm_param},
};
use jf_merkle_tree_compat::MerkleTreeScheme;
use moka::future::Cache;
use rand::Rng;
use serde::{Deserialize, Serialize};
use tokio::{sync::OnceCell, time::timeout};
use url::Url;
use vbs::version::Version;

use self::{
    accounts::{current_participation_accounts, epoch_accounts},
    data_source::{
        HotShotConfigDataSource, NodeKeysDataSource, NodeStateDataSource, StateSignatureDataSource,
    },
};
use crate::{
    SeqTypes,
    api::{
        context::{ApiContext, ConsensusSource, NodeLightClient},
        data_source::TokenDataSource,
    },
    catchup::{
        CatchupStorage, add_fee_accounts_to_state, add_v1_reward_accounts_to_state,
        add_v2_reward_accounts_to_state,
    },
    request_response::{
        RequestResponseProtocol,
        data_source::{retain_v1_reward_accounts, retain_v2_reward_accounts},
        request::{Request, Response},
    },
    state::reward_proof_boundary,
    state_cert::{StateCertFetchError, ensure_cert_can_exist, validate_state_cert},
};
#[cfg(any(test, feature = "testing"))]
use crate::{SequencerApiVersion, SequencerContext};

mod accounts;
pub mod context;
pub mod data_source;
pub mod fs;
pub mod light_client;
pub mod options;
/// The query service over a SQL database, with one module per backend.
pub mod sql {
    pub mod postgres;
    pub mod sqlite;
}
pub mod state;
pub mod unlock_schedule;
mod update;

pub use options::Options;
pub use update::{ApiSink, DecideSink};

pub type BlocksFrontier = <BlockMerkleTree as MerkleTreeScheme>::MembershipProof;

type BoxLazy<T> = Pin<Arc<Lazy<T, BoxFuture<'static, T>>>>;

#[derive(Derivative)]
#[derivative(Clone(bound = ""), Debug(bound = ""))]
struct ApiState {
    // The node context is initialized lazily so we can start the API (and healthcheck endpoints)
    // before consensus has started. Any endpoint that uses consensus state will wait for
    // initialization to finish, but endpoints that do not require a consensus handle can proceed
    // without waiting.
    #[derivative(Debug = "ignore")]
    context: BoxLazy<Box<dyn ApiContext>>,

    // we cache `token_supply` for up to an hour, to avoid repeatedly querying the contract for information that rarely changes
    token_supply: Cache<(), U256>,
}

impl ApiState {
    fn new(context_init: impl Future<Output = Box<dyn ApiContext>> + Send + 'static) -> Self {
        Self {
            context: Arc::pin(Lazy::from_future(context_init.boxed())),
            token_supply: Cache::builder()
                .max_capacity(1)
                .time_to_live(Duration::from_secs(3600))
                .build(),
        }
    }

    async fn context(&self) -> &dyn ApiContext {
        self.context.as_ref().get().await.get_ref().as_ref()
    }

    async fn consensus(&self) -> Arc<dyn ConsensusSource> {
        self.context().await.consensus()
    }

    async fn membership(&self) -> Arc<dyn MembershipPersistence> {
        self.context().await.membership()
    }

    async fn state_certs(&self) -> Arc<dyn StateCertPersistence> {
        self.context().await.state_certs()
    }

    async fn network_config(&self) -> NetworkConfig<SeqTypes> {
        self.context().await.network_config()
    }

    /// The stake tables of the views before the first epoch.
    async fn genesis_stake_tables(&self) -> GenesisStakeTables<SeqTypes> {
        self.consensus()
            .await
            .membership_coordinator()
            .await
            .membership()
            .genesis_stake_tables()
    }
}

type StorageState<D> = ExtensibleDataSource<D, ApiState>;

impl<D: Send + Sync> TokenDataSource<SeqTypes> for StorageState<D> {
    async fn get_initial_supply_l1(&self) -> anyhow::Result<U256> {
        self.as_ref().get_initial_supply_l1().await
    }

    async fn get_total_supply_l1(&self) -> anyhow::Result<U256> {
        self.as_ref().get_total_supply_l1().await
    }

    async fn get_decided_header(&self) -> espresso_types::Header {
        self.as_ref().get_decided_header().await
    }
}

impl<D: Send + Sync> SubmitDataSource for StorageState<D> {
    async fn submit(&self, tx: Transaction) -> anyhow::Result<Commitment<Transaction>> {
        self.as_ref().submit(tx).await
    }
}

impl<D: Sync> StakeTableDataSource<SeqTypes> for StorageState<D> {
    /// Get the stake table for a given epoch, with its accounts
    async fn get_stake_table(
        &self,
        epoch: EpochNumber,
    ) -> anyhow::Result<StakeTableAccounts<SeqTypes>> {
        self.as_ref().get_stake_table(epoch).await
    }

    /// Get the stake table for the current epoch, with its accounts
    async fn get_stake_table_current(&self) -> anyhow::Result<StakeTableAccounts<SeqTypes>> {
        self.as_ref().get_stake_table_current().await
    }

    /// Get the DA stake table for a given epoch
    async fn get_da_stake_table(
        &self,
        epoch: EpochNumber,
    ) -> anyhow::Result<Vec<PeerConfig<SeqTypes>>> {
        self.as_ref().get_da_stake_table(epoch).await
    }

    /// Get the DA stake table for the current epoch if not provided
    async fn get_da_stake_table_current(
        &self,
    ) -> anyhow::Result<StakeTableWithEpochNumber<SeqTypes>> {
        self.as_ref().get_da_stake_table_current().await
    }

    /// Get all the validators
    async fn get_validators(
        &self,
        epoch: EpochNumber,
    ) -> anyhow::Result<AuthenticatedValidatorMap> {
        self.as_ref().get_validators(epoch).await
    }

    async fn get_block_reward(
        &self,
        epoch: Option<EpochNumber>,
    ) -> anyhow::Result<Option<RewardAmount>> {
        self.as_ref().get_block_reward(epoch).await
    }
    /// Get all the validator participation for the current epoch
    async fn current_proposal_participation(&self) -> HashMap<PubKey, f64> {
        self.as_ref().current_proposal_participation().await
    }
    /// Get all the validator participation for the previous epoch
    async fn proposal_participation(&self, epoch: EpochNumber) -> HashMap<PubKey, f64> {
        self.as_ref().proposal_participation(epoch).await
    }
    /// Get all the vote participation for the current epoch
    async fn current_vote_participation(&self) -> HashMap<PubKey, f64> {
        self.as_ref().current_vote_participation().await
    }
    /// Get all the vote participation for a given epoch
    async fn vote_participation(&self, epoch: EpochNumber) -> HashMap<PubKey, f64> {
        self.as_ref().vote_participation(epoch).await
    }

    async fn participation_accounts(&self, epoch: Option<EpochNumber>) -> ValidatorAccounts {
        self.as_ref().participation_accounts(epoch).await
    }

    async fn get_all_validators(
        &self,
        epoch: EpochNumber,
        offset: u64,
        limit: u64,
    ) -> anyhow::Result<Vec<RegisteredValidator<BLSPubKey>>> {
        self.as_ref().get_all_validators(epoch, offset, limit).await
    }

    async fn stake_table_events(
        &self,
        from_l1_block: u64,
        to_l1_block: u64,
    ) -> anyhow::Result<Vec<StakeTableEvent>> {
        self.as_ref()
            .stake_table_events(from_l1_block, to_l1_block)
            .await
    }
}

impl TokenDataSource<SeqTypes> for ApiState {
    async fn get_initial_supply_l1(&self) -> anyhow::Result<U256> {
        let node_state = self.context().await.node_state();
        let fetcher = node_state.coordinator.membership().fetcher().clone();
        Ok(fetcher.initial_supply_or_fetch().await?)
    }

    async fn get_total_supply_l1(&self) -> anyhow::Result<U256> {
        match self.token_supply.get(&()).await {
            Some(supply) => Ok(supply),
            None => {
                let node_state = self.context().await.node_state();
                let token_contract_address = node_state.token_contract_address().await?;

                let provider = node_state.l1_client.provider;

                let token = EspToken::new(token_contract_address, provider.clone());

                let supply = token
                    .totalSupply()
                    .call()
                    .await
                    .context("Failed to retrieve totalSupply from the contract")?;

                self.token_supply.insert((), supply).await;

                Ok(supply)
            },
        }
    }

    async fn get_decided_header(&self) -> espresso_types::Header {
        self.consensus()
            .await
            .decided_leaf()
            .await
            .block_header()
            .clone()
    }
}

impl StakeTableDataSource<SeqTypes> for ApiState {
    /// Get the stake table for a given epoch, with its accounts
    async fn get_stake_table(
        &self,
        epoch: EpochNumber,
    ) -> anyhow::Result<StakeTableAccounts<SeqTypes>> {
        let handle = self.consensus().await;
        let first_epoch = handle
            .membership_coordinator()
            .await
            .membership()
            .first_epoch();
        if epoch < first_epoch {
            return Err(anyhow::anyhow!(
                "requested stake table for epoch {epoch} is below the first epoch {first_epoch}"
            ));
        }
        let highest_epoch = handle.current_epoch().await.map(|e| e + 1);
        if Some(epoch) > highest_epoch {
            return Err(anyhow::anyhow!(
                "requested stake table for epoch {epoch} is beyond the current epoch + 1 \
                 {highest_epoch:?}"
            ));
        }
        let mem = handle
            .membership_coordinator()
            .await
            .stake_table_for_epoch(epoch)?;

        // `mem` holds one snapshot of the epoch, so an eviction cannot separate the table from its
        // accounts.
        Ok(StakeTableAccounts {
            table: StakeTableWithEpochNumber {
                epoch: Some(epoch),
                stake_table: mem.stake_table().cloned().collect(),
            },
            accounts: mem.snapshot().accounts().clone(),
        })
    }

    /// Get the stake table for the current epoch, with its accounts
    async fn get_stake_table_current(&self) -> anyhow::Result<StakeTableAccounts<SeqTypes>> {
        let Some(epoch) = self.consensus().await.current_epoch().await else {
            // Before the first epoch the stake table is the configured one.
            let stake_table = self
                .genesis_stake_tables()
                .await
                .stake_table()
                .cloned()
                .collect();
            return Ok(StakeTableAccounts {
                table: StakeTableWithEpochNumber {
                    epoch: None,
                    stake_table,
                },
                accounts: ValidatorAccounts::new(),
            });
        };
        self.get_stake_table(epoch).await
    }

    /// Get the DA stake table for a given epoch
    async fn get_da_stake_table(
        &self,
        epoch: EpochNumber,
    ) -> anyhow::Result<Vec<PeerConfig<SeqTypes>>> {
        let coordinator = self.consensus().await.membership_coordinator().await;
        Ok(coordinator
            .membership()
            .snapshot(epoch)
            .map(|s| s.da_stake_table().cloned().collect())
            .unwrap_or_default())
    }

    /// Get the DA stake table for the current epoch and return it along with the epoch number
    async fn get_da_stake_table_current(
        &self,
    ) -> anyhow::Result<StakeTableWithEpochNumber<SeqTypes>> {
        let epoch = self.consensus().await.current_epoch().await;
        let stake_table = match epoch {
            Some(epoch) => self.get_da_stake_table(epoch).await?,
            None => self
                .genesis_stake_tables()
                .await
                .da_stake_table()
                .cloned()
                .collect(),
        };

        Ok(StakeTableWithEpochNumber { epoch, stake_table })
    }

    async fn get_block_reward(
        &self,
        epoch: Option<EpochNumber>,
    ) -> anyhow::Result<Option<RewardAmount>> {
        let coordinator = self.consensus().await.membership_coordinator().await;

        let membership = coordinator.membership();
        let block_reward = match epoch {
            None => membership.fixed_block_reward(),
            Some(e) => membership.epoch_block_reward(e),
        };

        Ok(block_reward)
    }

    /// Get the whole validators map
    async fn get_validators(&self, e: EpochNumber) -> anyhow::Result<AuthenticatedValidatorMap> {
        Ok(self
            .consensus()
            .await
            .membership_coordinator()
            .await
            .membership_for_epoch(e)
            .context("membership not found")?
            .snapshot()
            .validators()
            .clone())
    }

    /// Get the current proposal participation.
    async fn current_proposal_participation(&self) -> HashMap<PubKey, f64> {
        self.consensus()
            .await
            .current_proposal_participation()
            .await
    }

    /// Get the proposal participation for a given epoch.
    async fn proposal_participation(&self, epoch: EpochNumber) -> HashMap<PubKey, f64> {
        self.consensus().await.proposal_participation(epoch).await
    }

    /// Get the current vote participation.
    async fn current_vote_participation(&self) -> HashMap<PubKey, f64> {
        self.consensus().await.current_vote_participation().await
    }

    /// Get the vote participation for a given epoch.
    async fn vote_participation(&self, epoch: EpochNumber) -> HashMap<PubKey, f64> {
        self.consensus().await.vote_participation(epoch).await
    }

    async fn participation_accounts(&self, epoch: Option<EpochNumber>) -> ValidatorAccounts {
        let consensus = self.consensus().await;
        let coordinator = consensus.membership_coordinator().await;
        let membership = coordinator.membership();
        if let Some(epoch) = epoch {
            return epoch_accounts(membership, epoch).await;
        }
        let Some(current) = consensus.current_epoch().await else {
            return ValidatorAccounts::new();
        };
        current_participation_accounts(current, |epoch| epoch_accounts(membership, epoch)).await
    }

    async fn get_all_validators(
        &self,
        epoch: EpochNumber,
        offset: u64,
        limit: u64,
    ) -> anyhow::Result<Vec<RegisteredValidator<BLSPubKey>>> {
        self.membership()
            .await
            .load_all_validators(epoch, offset, limit)
            .await
    }

    async fn stake_table_events(
        &self,
        from_l1_block: u64,
        to_l1_block: u64,
    ) -> anyhow::Result<Vec<StakeTableEvent>> {
        let (status, events) = self
            .membership()
            .await
            .load_events(from_l1_block, to_l1_block)
            .await?;
        ensure!(
            status == Some(EventsPersistenceRead::Complete),
            "some events in range [{from_l1_block}, {to_l1_block}] are not available ({status:?})"
        );
        Ok(events.into_iter().map(|(_, event)| event).collect())
    }
}

impl<D: Sync> RequestResponseDataSource<SeqTypes> for StorageState<D> {
    async fn request_vid_shares(
        &self,
        block_number: u64,
        vid_common_data: VidCommonQueryData<SeqTypes>,
        timeout_duration: Duration,
    ) -> BoxFuture<'static, anyhow::Result<Vec<VidShare>>> {
        self.as_ref()
            .request_vid_shares(block_number, vid_common_data, timeout_duration)
            .await
    }
}

#[async_trait]
impl<D: Sync> StateCertFetchingDataSource<SeqTypes> for StorageState<D> {
    async fn request_state_cert(
        &self,
        epoch: u64,
        timeout: Duration,
    ) -> Result<LightClientStateUpdateCertificateV2<SeqTypes>, StateCertFetchError> {
        self.as_ref().request_state_cert(epoch, timeout).await
    }
}

impl RequestResponseDataSource<SeqTypes> for ApiState {
    async fn request_vid_shares(
        &self,
        block_number: u64,
        vid_common_data: VidCommonQueryData<SeqTypes>,
        duration: Duration,
    ) -> BoxFuture<'static, anyhow::Result<Vec<VidShare>>> {
        self.context()
            .await
            .request_vid_shares(block_number, vid_common_data, duration)
    }
}

pub(super) fn request_vid_shares<P>(
    request_response_protocol: RequestResponseProtocol<P>,
    block_number: u64,
    vid_common_data: VidCommonQueryData<SeqTypes>,
    duration: Duration,
) -> BoxFuture<'static, anyhow::Result<Vec<VidShare>>>
where
    P: SequencerPersistence,
{
    async move {
        let total_weight = match vid_common_data.common() {
            VidCommon::V0(_) => {
                // TODO: This needs to be done via the stake table
                return Err(anyhow::anyhow!(
                    "V0 total weight calculation not supported yet"
                ));
            },
            VidCommon::V1(v1) => v1.total_weights,
            VidCommon::V2(v2) => v2.param.total_weights,
        };

        let avidm_param =
            init_avidm_param(total_weight).with_context(|| "failed to initialize avidm param")?;

        let VidCommitment::V1(local_payload_hash) = vid_common_data.payload_hash() else {
            bail!("V0 share verification not supported yet");
        };

        let request_id = rand::thread_rng().r#gen();
        let received_shares = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let received_shares_clone = received_shares.clone();
        let request_result: anyhow::Result<_, _> = timeout(
            duration,
            request_response_protocol.request_indefinitely::<_, _, _>(
                Request::VidShare(block_number, request_id),
                move |_request, response| {
                    let avidm_param = avidm_param.clone();
                    let received_shares = received_shares_clone.clone();
                    async move {
                        let Response::VidShare(VidShare::V1(received_share)) = response else {
                            bail!("V0 share verification not supported yet");
                        };
                        let Ok(Ok(_)) = AvidMScheme::verify_share(
                            &avidm_param,
                            &local_payload_hash,
                            &received_share,
                        ) else {
                            bail!("share verification failed");
                        };
                        received_shares.lock().push(received_share);

                        bail!("waiting for more shares");

                        #[allow(unreachable_code)]
                        Ok(())
                    }
                },
            ),
        )
        .await;

        match request_result {
            // Timing out is the success path: the request runs until the deadline.
            Err(_) => Ok(received_shares
                .lock()
                .clone()
                .into_iter()
                .map(VidShare::V1)
                .collect()),
            Ok(Err(e)) => Err(e).with_context(|| "failed to request vid shares"),
            Ok(Ok(_)) => bail!("this should not be possible"),
        }
    }
    .boxed()
}

#[async_trait]
impl StateCertFetchingDataSource<SeqTypes> for ApiState {
    async fn request_state_cert(
        &self,
        epoch: u64,
        timeout: Duration,
    ) -> Result<LightClientStateUpdateCertificateV2<SeqTypes>, StateCertFetchError> {
        let handle = self.consensus().await;
        let coordinator = handle.membership_coordinator().await;
        let epoch_height = *coordinator.epoch_height();
        let decided = handle.decided_leaf().await;
        ensure_cert_can_exist(
            EpochNumber::new(epoch),
            coordinator.membership().first_epoch(),
            epoch_height,
            decided.epoch(epoch_height).map(|_| decided.height()),
            handle.current_epoch().await,
        )?;

        tracing::info!("fetching state certificate for epoch={epoch}");
        if let Err(err) = coordinator.stake_table_for_epoch(EpochNumber::new(epoch)) {
            tracing::warn!(
                "Failed to get membership for epoch {epoch}: {err:#}. Waiting for catchup"
            );

            coordinator
                .wait_for_catchup(EpochNumber::new(epoch))
                .await
                .map_err(|e| {
                    StateCertFetchError::Other(
                        anyhow::Error::new(e)
                            .context(format!("failed to catch up for stake table epoch={epoch}")),
                    )
                })?;
        }

        let membership = coordinator
            .stake_table_for_epoch(EpochNumber::new(epoch))
            .map_err(|e| {
                StateCertFetchError::Other(
                    anyhow::Error::new(e)
                        .context(format!("failed to get stake table for epoch={epoch}")),
                )
            })?;

        let stake_table = HSStakeTable::from_iter(membership.stake_table());

        let state_catchup = self.context().await.node_state().state_catchup.clone();

        let result = tokio::time::timeout(timeout, state_catchup.fetch_state_cert(epoch)).await;

        match result {
            Err(_) => Err(StateCertFetchError::FetchError(anyhow::anyhow!(
                "timeout while fetching state cert for epoch {epoch}"
            ))),
            Ok(Ok(cert)) => {
                // Validation errors should be mapped to ValidationError
                validate_state_cert(
                    &cert,
                    &stake_table,
                    EpochNumber::new(epoch),
                    epoch_height,
                    &handle.upgrade_lock().await,
                )
                .map_err(|e| {
                    StateCertFetchError::ValidationError(e.context(format!("epoch={epoch}")))
                })?;

                tracing::info!("fetched and validated state certificate for epoch {epoch}");
                Ok(cert)
            },
            Ok(Err(e)) => Err(StateCertFetchError::FetchError(
                e.context(format!("epoch={epoch}")),
            )),
        }
    }
}

// Thin wrapper implementations that delegate to persistence
#[async_trait]
impl<D: Sync> StateCertDataSource for StorageState<D> {
    async fn get_state_cert_by_epoch(
        &self,
        epoch: u64,
    ) -> anyhow::Result<Option<LightClientStateUpdateCertificateV2<SeqTypes>>> {
        self.as_ref().get_state_cert_by_epoch(epoch).await
    }

    async fn insert_state_cert(
        &self,
        epoch: u64,
        cert: LightClientStateUpdateCertificateV2<SeqTypes>,
    ) -> anyhow::Result<()> {
        self.as_ref().insert_state_cert(epoch, cert).await
    }
}

#[async_trait]
impl StateCertDataSource for ApiState {
    async fn get_state_cert_by_epoch(
        &self,
        epoch: u64,
    ) -> anyhow::Result<Option<LightClientStateUpdateCertificateV2<SeqTypes>>> {
        self.state_certs()
            .await
            .get_state_cert_by_epoch(epoch)
            .await
    }

    async fn insert_state_cert(
        &self,
        epoch: u64,
        cert: LightClientStateUpdateCertificateV2<SeqTypes>,
    ) -> anyhow::Result<()> {
        self.state_certs()
            .await
            .insert_state_cert(epoch, cert)
            .await
    }
}

impl SubmitDataSource for ApiState {
    async fn submit(&self, tx: Transaction) -> anyhow::Result<Commitment<Transaction>> {
        let handle = self.consensus().await;

        // Fetch full chain config from the validated state, if present.
        // This is necessary because we support chain config upgrades,
        // so the updated chain config is found in the validated state.
        let cf = handle
            .decided_state()
            .await
            .and_then(|state| state.chain_config.resolve());

        // Use the chain config from the validated state if available,
        // otherwise, use the node state's chain config
        // The node state's chain config is the node's base version chain config
        let cf = match cf {
            Some(cf) => cf,
            None => self.node_state().await.chain_config,
        };

        let max_block_size: u64 = cf.max_block_size.into();
        let txn_size = tx.payload().len() as u64;

        // reject transaction bigger than block size
        if txn_size > max_block_size {
            return Err(SubmitError::Invalid(format!(
                "transaction size ({txn_size}) is greater than max_block_size ({max_block_size})"
            ))
            .into());
        }

        handle.submit_transaction(tx).await
    }
}

impl<D: Sync> NodeStateDataSource for StorageState<D> {
    async fn node_state(&self) -> NodeState {
        self.as_ref().node_state().await
    }
}

impl<D: CatchupStorage + Send + Sync> data_source::DatabaseMetadataSource for StorageState<D>
where
    D: data_source::DatabaseMetadataSource + Send + Sync,
{
    async fn get_table_sizes(&self) -> anyhow::Result<Vec<TableSize>> {
        self.inner().get_table_sizes().await
    }

    async fn get_migration_status(&self) -> anyhow::Result<Vec<MigrationStatus>> {
        self.inner().get_migration_status().await
    }
}

impl<D: CatchupStorage + Send + Sync> data_source::PruningDataSource for StorageState<D>
where
    D: data_source::PruningDataSource + Send + Sync,
{
    async fn get_oldest_block(
        &self,
    ) -> anyhow::Result<Option<hotshot_query_service::availability::BlockQueryData<crate::SeqTypes>>>
    {
        self.inner().get_oldest_block().await
    }

    async fn get_oldest_leaf(
        &self,
    ) -> anyhow::Result<Option<hotshot_query_service::availability::LeafQueryData<crate::SeqTypes>>>
    {
        self.inner().get_oldest_leaf().await
    }
}

impl<D: CatchupStorage + Send + Sync> CatchupDataSource for StorageState<D> {
    #[tracing::instrument(skip(self, instance))]
    async fn get_accounts(
        &self,
        instance: &NodeState,
        height: u64,
        view: ViewNumber,
        accounts: &[FeeAccount],
    ) -> anyhow::Result<FeeMerkleTree> {
        // Check if we have the desired state in memory.
        match self
            .as_ref()
            .get_accounts(instance, height, view, accounts)
            .await
        {
            Ok(accounts) => return Ok(accounts),
            Err(err) => {
                tracing::info!("accounts not in memory, trying storage: {err:#}");
            },
        }

        // Try storage.
        let (tree, leaf) = self
            .inner()
            .get_accounts(instance, height, view, accounts)
            .await
            .context("accounts not in memory, and could not fetch from storage")?;
        // If we successfully fetched accounts from storage, try to add them back into the in-memory
        // state.

        let handle = self.as_ref().consensus().await;
        if let Err(err) = add_fee_accounts_to_state(&*handle, &view, accounts, &tree, leaf).await {
            tracing::warn!(?view, "cannot update fetched account state: {err:#}");
        }
        tracing::info!(?view, "updated with fetched account state");

        Ok(tree)
    }

    #[tracing::instrument(skip(self, instance))]
    async fn get_frontier(
        &self,
        instance: &NodeState,
        height: u64,
        view: ViewNumber,
    ) -> anyhow::Result<BlocksFrontier> {
        // Check if we have the desired state in memory.
        match self.as_ref().get_frontier(instance, height, view).await {
            Ok(frontier) => return Ok(frontier),
            Err(err) => {
                tracing::info!("frontier is not in memory, trying storage: {err:#}");
            },
        }

        // Try storage.
        self.inner().get_frontier(instance, height, view).await
    }

    async fn get_chain_config(
        &self,
        commitment: Commitment<ChainConfig>,
    ) -> anyhow::Result<ChainConfig> {
        // Check if we have the desired state in memory.
        match self.as_ref().get_chain_config(commitment).await {
            Ok(cf) => return Ok(cf),
            Err(err) => {
                tracing::info!("chain config is not in memory, trying storage: {err:#}");
            },
        }

        // Try storage.
        self.inner().get_chain_config(commitment).await
    }
    async fn get_leaf_chain(&self, height: u64) -> anyhow::Result<Vec<Leaf2>> {
        self.inner().get_leaf_chain(height).await
    }

    async fn get_cert2(
        &self,
        height: u64,
    ) -> anyhow::Result<Option<espresso_types::Certificate2<SeqTypes>>> {
        self.inner().load_cert2(height).await
    }

    #[tracing::instrument(skip(self, instance))]
    async fn get_reward_accounts_v2(
        &self,
        instance: &NodeState,
        height: u64,
        view: ViewNumber,
        accounts: &[RewardAccountV2],
    ) -> anyhow::Result<RewardMerkleTreeV2> {
        // Check if we have the desired state in memory.
        match self
            .as_ref()
            .get_reward_accounts_v2(instance, height, view, accounts)
            .await
        {
            Ok(accounts) => return Ok(accounts),
            Err(err) => {
                tracing::info!("reward accounts not in memory, trying storage: {err:#}");
            },
        }

        // Try storage.
        let (tree, leaf) = self
            .inner()
            .get_reward_accounts_v2(instance, height, view, accounts)
            .await
            .context("accounts not in memory, and could not fetch from storage")?;

        // If we successfully fetched accounts from storage, try to add them back into the in-memory
        // state.
        let handle = self.as_ref().consensus().await;
        if let Err(err) =
            add_v2_reward_accounts_to_state(&*handle, &view, accounts, &tree, leaf).await
        {
            tracing::warn!(?view, "cannot update fetched account state: {err:#}");
        }
        tracing::info!(?view, "updated with fetched account state");

        Ok(tree)
    }

    #[tracing::instrument(skip(self, instance))]
    async fn get_reward_accounts_v1(
        &self,
        instance: &NodeState,
        height: u64,
        view: ViewNumber,
        accounts: &[RewardAccountV1],
    ) -> anyhow::Result<RewardMerkleTreeV1> {
        // Check if we have the desired state in memory.
        match self
            .as_ref()
            .get_reward_accounts_v1(instance, height, view, accounts)
            .await
        {
            Ok(accounts) => return Ok(accounts),
            Err(err) => {
                tracing::info!("reward accounts not in memory, trying storage: {err:#}");
            },
        }

        // Try storage.
        let (tree, leaf) = self
            .inner()
            .get_reward_accounts_v1(instance, height, view, accounts)
            .await
            .context("accounts not in memory, and could not fetch from storage")?;

        // If we successfully fetched accounts from storage, try to add them back into the in-memory
        // state.
        let handle = self.as_ref().consensus().await;
        if let Err(err) =
            add_v1_reward_accounts_to_state(&*handle, &view, accounts, &tree, leaf).await
        {
            tracing::warn!(?view, "cannot update fetched account state: {err:#}");
        }
        tracing::info!(?view, "updated with fetched account state");

        Ok(tree)
    }

    async fn get_reward_merkle_tree_v2(
        &self,
        height: u64,
        view: ViewNumber,
    ) -> anyhow::Result<Vec<u8>> {
        match self.as_ref().get_reward_merkle_tree_v2(height, view).await {
            Ok(tree) => return Ok(tree),
            Err(err) => {
                tracing::info!("reward merkle tree is not in memory, trying storage: {err:#}");
            },
        }
        self.inner()
            .load_serialized_reward_merkle_tree_v2(height)
            .await
    }

    #[tracing::instrument(skip(self))]
    async fn get_state_cert(
        &self,
        epoch: u64,
    ) -> anyhow::Result<LightClientStateUpdateCertificateV2<SeqTypes>> {
        self.as_ref()
            .state_certs()
            .await
            .get_state_cert_by_epoch(epoch)
            .await?
            .context(format!("state cert for epoch {epoch} not found"))
    }
}

impl NodeStateDataSource for ApiState {
    async fn node_state(&self) -> NodeState {
        self.context().await.node_state()
    }
}

impl CatchupDataSource for ApiState {
    #[tracing::instrument(skip(self, _instance))]
    async fn get_accounts(
        &self,
        _instance: &NodeState,
        height: u64,
        view: ViewNumber,
        accounts: &[FeeAccount],
    ) -> anyhow::Result<FeeMerkleTree> {
        let state = self.consensus().await.state(view).await.context(format!(
            "state not available for height {height}, view {view}"
        ))?;
        retain_accounts(&state.fee_merkle_tree, accounts.iter().copied())
    }

    #[tracing::instrument(skip(self, _instance))]
    async fn get_frontier(
        &self,
        _instance: &NodeState,
        height: u64,
        view: ViewNumber,
    ) -> anyhow::Result<BlocksFrontier> {
        let state = self.consensus().await.state(view).await.context(format!(
            "state not available for height {height}, view {view}"
        ))?;
        let tree = &state.block_merkle_tree;
        let frontier = tree.lookup(tree.num_leaves() - 1).expect_ok()?.1;
        Ok(frontier)
    }

    async fn get_chain_config(
        &self,
        commitment: Commitment<ChainConfig>,
    ) -> anyhow::Result<ChainConfig> {
        let state = self
            .consensus()
            .await
            .decided_state()
            .await
            .context("decided state not available")?;
        let chain_config = state.chain_config;

        if chain_config.commit() == commitment {
            chain_config.resolve().context("chain config found")
        } else {
            bail!("chain config not found")
        }
    }

    #[tracing::instrument(skip(self, _instance))]
    async fn get_reward_accounts_v2(
        &self,
        _instance: &NodeState,
        height: u64,
        view: ViewNumber,
        accounts: &[RewardAccountV2],
    ) -> anyhow::Result<RewardMerkleTreeV2> {
        let state = self.consensus().await.state(view).await.context(format!(
            "state not available for height {height}, view {view}"
        ))?;

        retain_v2_reward_accounts(&state.reward_merkle_tree_v2, accounts.iter().copied())
    }

    #[tracing::instrument(skip(self, _instance))]
    async fn get_reward_accounts_v1(
        &self,
        _instance: &NodeState,
        height: u64,
        view: ViewNumber,
        accounts: &[RewardAccountV1],
    ) -> anyhow::Result<RewardMerkleTreeV1> {
        let state = self.consensus().await.state(view).await.context(format!(
            "state not available for height {height}, view {view}"
        ))?;

        retain_v1_reward_accounts(&state.reward_merkle_tree_v1, accounts.iter().copied())
    }

    async fn get_reward_merkle_tree_v2(
        &self,
        height: u64,
        view: ViewNumber,
    ) -> anyhow::Result<Vec<u8>> {
        let state = self.consensus().await.state(view).await.context(format!(
            "state not available for height {height}, view {view}"
        ))?;

        let tree_data = TryInto::<RewardMerkleTreeV2Data>::try_into(&state.reward_merkle_tree_v2)
            .inspect_err(
            |err| tracing::debug!(%err, height, %view, "cannot serve reward merkle tree"),
        )?;
        let merkle_tree_bytes = bincode::serialize(&tree_data)
            .context("Merkle tree serialization failed; this should never happen.")?;

        Ok(merkle_tree_bytes)
    }

    async fn get_state_cert(
        &self,
        epoch: u64,
    ) -> anyhow::Result<LightClientStateUpdateCertificateV2<SeqTypes>> {
        self.get_state_cert_by_epoch(epoch)
            .await?
            .context(format!("state cert not found for epoch {epoch}"))
    }
}

impl<D: Sync> HotShotConfigDataSource for StorageState<D> {
    async fn get_config(&self) -> PublicNetworkConfig {
        self.as_ref().network_config().await.into()
    }
}

impl HotShotConfigDataSource for ApiState {
    async fn get_config(&self) -> PublicNetworkConfig {
        self.network_config().await.into()
    }
}

impl<D: Sync> NodeKeysDataSource for StorageState<D> {
    async fn node_public_keys(&self) -> Option<NodePublicKeys> {
        self.as_ref().node_public_keys().await
    }
}

impl NodeKeysDataSource for ApiState {
    async fn node_public_keys(&self) -> Option<NodePublicKeys> {
        let ctx = self.context().await;
        let config = ctx.validator_config()?;
        let consensus_key = config.public_key;
        let own_keys = [
            consensus_key,
            crate::own_consensus_key(config, SchemeId::SlhDsa),
        ];
        let eth_account = ctx
            .consensus()
            .membership_coordinator()
            .await
            .membership()
            .latest_account_for(&own_keys);
        Some(NodePublicKeys {
            eth_account,
            consensus_key,
            state_ver_key: config.state_public_key.clone(),
            x25519_key: config.x25519_keypair.as_ref().map(|kp| kp.public_key()),
            p2p_addr: config.p2p_addr.clone(),
            slh_dsa_key: config
                .private_key
                .slh_dsa()
                .map(|secret| secret.public_key()),
        })
    }
}

#[async_trait]
impl<D: Sync> StateSignatureDataSource for StorageState<D> {
    async fn get_state_signature(&self, height: u64) -> Option<LCV3StateSignatureRequestBody> {
        self.as_ref().get_state_signature(height).await
    }
}

#[async_trait]
impl StateSignatureDataSource for ApiState {
    async fn get_state_signature(&self, height: u64) -> Option<LCV3StateSignatureRequestBody> {
        self.context()
            .await
            .state_signatures()?
            .read()
            .await
            .get_signature(height)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
/// Representation of the RewardMerkleTreeV2 as a set of key-value pairs
pub struct RewardMerkleTreeV2Data {
    pub balances: Vec<(RewardAccountV2, RewardAmount)>,
}

impl TryInto<RewardMerkleTreeV2Data> for &RewardMerkleTreeV2 {
    type Error = anyhow::Error;
    // Required method
    fn try_into(self) -> anyhow::Result<RewardMerkleTreeV2Data> {
        let num_leaves = self.num_leaves();

        let balances: Vec<_> = self
            .iter()
            .map(|(account, balance)| (*account, *balance))
            .collect();

        if balances.len() as u64 == num_leaves {
            Ok(RewardMerkleTreeV2Data { balances })
        } else {
            bail!(
                "RewardMerkleTreeV2 is incomplete, some accounts are missing. Balances length: \
                 {}, num_leaves: {num_leaves}.",
                balances.len(),
            );
        }
    }
}

pub(crate) trait RewardMerkleTreeDataSource: Send + Sync + Clone + 'static {
    fn load_v1_reward_account_proof(
        &self,
        _height: u64,
        _account: RewardAccountV1,
    ) -> impl Send + Future<Output = anyhow::Result<RewardAccountQueryDataV1>>;

    fn save_and_gc_reward_tree_v2(
        &self,
        node_state: &NodeState,
        height: u64,
        version: Version,
        merkle_tree: &RewardMerkleTreeV2,
    ) -> impl Send + Future<Output = anyhow::Result<()>> {
        async move {
            self.save_reward_tree_v2(height, merkle_tree).await?;

            // Skip garbage collection in tests
            if cfg!(any(test, feature = "testing")) {
                return Ok(());
            }

            let finalized_hotshot_height = match node_state.finalized_hotshot_height().await {
                Ok(h) => h,
                Err(err) => {
                    tracing::warn!("failed to get finalized hotshot height: {err:#}");
                    return Ok(());
                },
            };

            let epoch_height = node_state
                .epoch_height
                .context("reward tree gc requires an epoch height")?;
            let gc_height =
                reward_tree_gc_height(height, finalized_hotshot_height, epoch_height, version);

            if let Err(err) = self.garbage_collect(gc_height).await {
                tracing::info!(gc_height, "failed to garbage collect: {err:#}");
            }

            Ok(())
        }
    }

    /// Store `merkle_tree`, the whole reward tree at `height`, as key-value pairs.
    fn save_reward_tree_v2(
        &self,
        height: u64,
        merkle_tree: &RewardMerkleTreeV2,
    ) -> impl Send + Future<Output = anyhow::Result<()>> {
        async move {
            // Every caller holds the whole tree: the merklized state loop always applies full
            // blocks, and the trees it starts from are whole. So an incomplete tree here indicates
            // something is seriously wrong.
            let tree_data = TryInto::<RewardMerkleTreeV2Data>::try_into(merkle_tree).inspect_err(
                |err| tracing::error!(%err, height, "cannot persist incomplete RewardMerkleTreeV2"),
            )?;
            let serialization =
                bincode::serialize(&tree_data).context("Merkle tree serialization failed")?;
            self.persist_tree(height, serialization).await
        }
    }

    fn persist_reward_proofs(
        &self,
        node_state: &NodeState,
        height: u64,
        version: Version,
    ) -> impl Send + Future<Output = anyhow::Result<()>>;

    fn load_reward_merkle_tree_v2(
        &self,
        height: u64,
    ) -> impl Send + Future<Output = anyhow::Result<PermittedRewardMerkleTreeV2>> {
        async move {
            let tree_bytes = self.load_tree(height).await?;

            let tree_data = bincode::deserialize::<RewardMerkleTreeV2Data>(&tree_bytes).context(
                "Failed to deserialize RewardMerkleTreeV2 for height {height} from storage; this \
                 should never happen.",
            )?;

            PermittedRewardMerkleTreeV2::try_from_kv_set(tree_data.balances)
                .await
                .context("Failed to reconstruct reward merkle tree from storage")
        }
    }

    /// Returns the RewardMerkleTreeV2 for height <= requested height
    ///
    /// After V5 the tree is only written at epoch boundaries, so `reward_merkle_tree_v2_data`
    /// has no row for most heights. Within an epoch the tree doesn't change, so the previous
    /// boundary's tree matches the current block's reward root but only if we're actually in
    /// the same epoch. The caller is responsible for checking the returned tree's commitment
    /// against the header at `height`.
    /// if they differ we loaded a tree from an older epoch.
    fn load_latest_reward_merkle_tree_v2(
        &self,
        height: u64,
    ) -> impl Send + Future<Output = anyhow::Result<PermittedRewardMerkleTreeV2>> {
        async move {
            let tree_bytes = self.load_latest_tree(height).await?;

            let tree_data = bincode::deserialize::<RewardMerkleTreeV2Data>(&tree_bytes)
                .context("Failed to deserialize RewardMerkleTreeV2 from storage")?;

            PermittedRewardMerkleTreeV2::try_from_kv_set(tree_data.balances)
                .await
                .context("Failed to reconstruct reward merkle tree from storage")
        }
    }

    fn load_reward_account_proof_v2(
        &self,
        _height: u64,
        _account: RewardAccountV2,
    ) -> impl Send + Future<Output = anyhow::Result<RewardAccountQueryDataV2>> {
        async {
            bail!("load_reward_account_proof_v2 is not supported for this data source");
        }
    }

    fn load_latest_reward_account_proof_v2(
        &self,
        account: RewardAccountV2,
    ) -> impl Send + Future<Output = anyhow::Result<RewardAccountQueryDataV2>> {
        async move {
            let serialized_account = bincode::serialize(&account).context(
                "Failed to serialize RewardAccountV2 for lookup; this should never happen.",
            )?;
            let proof_bytes = self.load_latest_proof(serialized_account).await?;

            bincode::deserialize::<RewardAccountQueryDataV2>(&proof_bytes).context(
                "Failed to deserialize RewardAccountQueryDataV2 for account {account} from \
                 storage; this should never happen.",
            )
        }
    }

    fn persist_tree(
        &self,
        height: u64,
        merkle_tree: Vec<u8>,
    ) -> impl Send + Future<Output = anyhow::Result<()>>;

    fn load_tree(&self, height: u64) -> impl Send + Future<Output = anyhow::Result<Vec<u8>>>;

    /// Load the latest serialized reward merkle tree v2 at height `<= height`.
    fn load_latest_tree(&self, height: u64)
    -> impl Send + Future<Output = anyhow::Result<Vec<u8>>>;

    fn persist_proofs(
        &self,
        height: u64,
        proofs: impl Iterator<Item = (Vec<u8>, Vec<u8>)> + Send,
    ) -> impl Send + Future<Output = anyhow::Result<()>>;

    fn load_proof(
        &self,
        height: u64,
        account: Vec<u8>,
        epoch_height: u64,
    ) -> impl Send + Future<Output = anyhow::Result<Vec<u8>>>;

    fn load_latest_proof(
        &self,
        account: Vec<u8>,
    ) -> impl Send + Future<Output = anyhow::Result<Vec<u8>>>;

    fn proof_exists(&self, height: u64) -> impl Send + Future<Output = bool>;

    /// garbage collects merkle tree data for blocks strictly older than `height`
    fn garbage_collect(&self, height: u64) -> impl Send + Future<Output = anyhow::Result<()>>;
}

/// The height below which reward tree GC deletes trees and proofs, after the state loop stored the
/// tree at `height` of protocol `version`, while the L1 light client has finalized `finalized`.
///
/// keep recent epochs reward trees
///   - staking-api-service at startup calls `reward-amounts` at
///     `epoch_start - 1`, which needs the previous epoch's last-block
///     tree on disk.
///   - Per epoch reward (EPOCH_REWARD_VERSION+): `fetch_and_calculate`
///     reads the previous epoch's last block tree to compute the next
///     epoch's rewards.
///
/// keep the tree that reward claims (`reward-claim-input`) at `finalized` read
///   - EPOCH_REWARD_VERSION+: the epoch boundary at or below `finalized`, as in
///     `persist_reward_proofs`. It lies below `finalized`, so GC must keep it
///     however far the light client lags behind `height`.
///   - Earlier versions: the tree at `finalized` itself.
fn reward_tree_gc_height(height: u64, finalized: u64, epoch_height: u64, version: Version) -> u64 {
    // EPOCH_REWARD_VERSION (V5)+ only persists a tree at each epoch boundary,
    // so 5 epochs = 5 trees on disk. Earlier versions persist a tree at
    // every block, so 1 epoch is already epoch_height trees; keeping more
    // would be expensive. We only need 1 epoch for both, but the extra
    // trees are cheap for V5+ so it doesn't make much of a difference.
    let epochs_to_retain = if version >= versions::EPOCH_REWARD_VERSION {
        5
    } else {
        1
    };
    let current_epoch = epoch_from_block_number(height, epoch_height);
    // The last block of epoch `current_epoch - epochs_to_retain`.
    let oldest_retained_boundary = current_epoch.saturating_sub(epochs_to_retain) * epoch_height;

    let claim_tree = if version >= versions::EPOCH_REWARD_VERSION {
        // Before the first boundary no proofs exist yet; keeping every tree from `finalized` up
        // keeps the first boundary, which a later claim reads.
        reward_proof_boundary(finalized, epoch_height).unwrap_or(finalized)
    } else {
        finalized
    };
    oldest_retained_boundary.min(claim_tree)
}

impl RewardMerkleTreeDataSource for hotshot_query_service::data_source::MetricsDataSource {
    fn load_v1_reward_account_proof(
        &self,
        _height: u64,
        _account: RewardAccountV1,
    ) -> impl Send + Future<Output = anyhow::Result<RewardAccountQueryDataV1>> {
        async {
            bail!("reward merklized state is not supported for this data source");
        }
    }

    fn persist_reward_proofs(
        &self,
        _node_state: &NodeState,
        _height: u64,
        _version: Version,
    ) -> impl Send + Future<Output = anyhow::Result<()>> {
        async {
            bail!("reward merklized state is not supported for this data source");
        }
    }

    fn persist_tree(
        &self,
        _height: u64,
        _merkle_tree: Vec<u8>,
    ) -> impl Send + Future<Output = anyhow::Result<()>> {
        async move {
            bail!("reward merklized state is not supported for this data source");
        }
    }

    fn load_tree(&self, _height: u64) -> impl Send + Future<Output = anyhow::Result<Vec<u8>>> {
        async move {
            bail!("reward merklized state is not supported for this data source");
        }
    }

    fn load_latest_tree(
        &self,
        _height: u64,
    ) -> impl Send + Future<Output = anyhow::Result<Vec<u8>>> {
        async move {
            bail!("reward merklized state is not supported for this data source");
        }
    }

    fn garbage_collect(&self, _height: u64) -> impl Send + Future<Output = anyhow::Result<()>> {
        async move {
            bail!("reward merklized state is not supported for this data source");
        }
    }

    fn persist_proofs(
        &self,
        _height: u64,
        _proofs: impl Iterator<Item = (Vec<u8>, Vec<u8>)> + Send,
    ) -> impl Send + Future<Output = anyhow::Result<()>> {
        async move {
            bail!("reward merklized state is not supported for this data source");
        }
    }

    fn load_proof(
        &self,
        _height: u64,
        _account: Vec<u8>,
        _epoch_height: u64,
    ) -> impl Send + Future<Output = anyhow::Result<Vec<u8>>> {
        async move {
            bail!("reward merklized state is not supported for this data source");
        }
    }

    fn load_latest_proof(
        &self,
        _account: Vec<u8>,
    ) -> impl Send + Future<Output = anyhow::Result<Vec<u8>>> {
        async move {
            bail!("reward merklized state is not supported for this data source");
        }
    }

    fn proof_exists(&self, _height: u64) -> impl Send + Future<Output = bool> {
        async move { false }
    }
}

impl<T, S> RewardMerkleTreeDataSource
    for hotshot_query_service::data_source::ExtensibleDataSource<T, S>
where
    T: RewardMerkleTreeDataSource,
    S: Send + Sync + Clone + NodeStateDataSource + 'static,
{
    async fn load_v1_reward_account_proof(
        &self,
        height: u64,
        account: RewardAccountV1,
    ) -> anyhow::Result<RewardAccountQueryDataV1> {
        self.inner()
            .load_v1_reward_account_proof(height, account)
            .await
    }

    async fn load_reward_account_proof_v2(
        &self,
        height: u64,
        account: RewardAccountV2,
    ) -> anyhow::Result<RewardAccountQueryDataV2> {
        let epoch_height = self
            .as_ref()
            .node_state()
            .await
            .epoch_height
            .context("epoch height not found")?;
        let serialized_account = bincode::serialize(&account)
            .context("Failed to serialize RewardAccountV2 for lookup; this should never happen.")?;
        let proof_bytes = self
            .inner()
            .load_proof(height, serialized_account, epoch_height)
            .await?;

        bincode::deserialize::<RewardAccountQueryDataV2>(&proof_bytes)
            .context("Failed to deserialize RewardAccountQueryDataV2 from storage")
    }

    fn persist_tree(
        &self,
        height: u64,
        merkle_tree: Vec<u8>,
    ) -> impl Send + Future<Output = anyhow::Result<()>> {
        async move { self.inner().persist_tree(height, merkle_tree).await }
    }

    fn load_tree(&self, height: u64) -> impl Send + Future<Output = anyhow::Result<Vec<u8>>> {
        async move { self.inner().load_tree(height).await }
    }

    fn load_latest_tree(
        &self,
        height: u64,
    ) -> impl Send + Future<Output = anyhow::Result<Vec<u8>>> {
        async move { self.inner().load_latest_tree(height).await }
    }

    fn garbage_collect(&self, height: u64) -> impl Send + Future<Output = anyhow::Result<()>> {
        async move { self.inner().garbage_collect(height).await }
    }

    fn persist_proofs(
        &self,
        height: u64,
        proofs: impl Iterator<Item = (Vec<u8>, Vec<u8>)> + Send,
    ) -> impl Send + Future<Output = anyhow::Result<()>> {
        async move { self.inner().persist_proofs(height, proofs).await }
    }

    fn load_proof(
        &self,
        height: u64,
        account: Vec<u8>,
        epoch_height: u64,
    ) -> impl Send + Future<Output = anyhow::Result<Vec<u8>>> {
        async move { self.inner().load_proof(height, account, epoch_height).await }
    }

    fn load_latest_proof(
        &self,
        account: Vec<u8>,
    ) -> impl Send + Future<Output = anyhow::Result<Vec<u8>>> {
        async move { self.inner().load_latest_proof(account).await }
    }

    fn proof_exists(&self, height: u64) -> impl Send + Future<Output = bool> {
        async move { self.inner().proof_exists(height).await }
    }

    fn persist_reward_proofs(
        &self,
        node_state: &NodeState,
        height: u64,
        version: Version,
    ) -> impl Send + Future<Output = anyhow::Result<()>> {
        async move {
            self.inner()
                .persist_reward_proofs(node_state, height, version)
                .await
        }
    }
}

// Implement Reward MerkleTreeDataSource for Arc<D> to allow shared ownership
impl<D> RewardMerkleTreeDataSource for Arc<D>
where
    D: RewardMerkleTreeDataSource,
{
    async fn load_v1_reward_account_proof(
        &self,
        height: u64,
        account: RewardAccountV1,
    ) -> anyhow::Result<RewardAccountQueryDataV1> {
        (**self).load_v1_reward_account_proof(height, account).await
    }

    fn persist_tree(
        &self,
        height: u64,
        merkle_tree: Vec<u8>,
    ) -> impl Send + Future<Output = anyhow::Result<()>> {
        async move { (**self).persist_tree(height, merkle_tree).await }
    }

    fn load_tree(&self, height: u64) -> impl Send + Future<Output = anyhow::Result<Vec<u8>>> {
        async move { (**self).load_tree(height).await }
    }

    fn load_latest_tree(
        &self,
        height: u64,
    ) -> impl Send + Future<Output = anyhow::Result<Vec<u8>>> {
        async move { (**self).load_latest_tree(height).await }
    }

    fn load_reward_merkle_tree_v2(
        &self,
        height: u64,
    ) -> impl Send + Future<Output = anyhow::Result<PermittedRewardMerkleTreeV2>> {
        async move { (**self).load_reward_merkle_tree_v2(height).await }
    }

    fn load_reward_account_proof_v2(
        &self,
        height: u64,
        account: RewardAccountV2,
    ) -> impl Send + Future<Output = anyhow::Result<RewardAccountQueryDataV2>> {
        async move { (**self).load_reward_account_proof_v2(height, account).await }
    }

    fn persist_proofs(
        &self,
        height: u64,
        proofs: impl Iterator<Item = (Vec<u8>, Vec<u8>)> + Send,
    ) -> impl Send + Future<Output = anyhow::Result<()>> {
        async move { (**self).persist_proofs(height, proofs).await }
    }

    fn persist_reward_proofs(
        &self,
        node_state: &NodeState,
        height: u64,
        version: Version,
    ) -> impl Send + Future<Output = anyhow::Result<()>> {
        async move {
            (**self)
                .persist_reward_proofs(node_state, height, version)
                .await
        }
    }

    fn load_proof(
        &self,
        height: u64,
        account: Vec<u8>,
        epoch_height: u64,
    ) -> impl Send + Future<Output = anyhow::Result<Vec<u8>>> {
        async move { (**self).load_proof(height, account, epoch_height).await }
    }

    fn proof_exists(&self, height: u64) -> impl Send + Future<Output = bool> {
        async move { (**self).proof_exists(height).await }
    }

    fn load_latest_proof(
        &self,
        account: Vec<u8>,
    ) -> impl Send + Future<Output = anyhow::Result<Vec<u8>>> {
        async move { (**self).load_latest_proof(account).await }
    }

    fn garbage_collect(&self, height: u64) -> impl Send + Future<Output = anyhow::Result<()>> {
        async move { (**self).garbage_collect(height).await }
    }
}

pub(crate) fn light_client_genesis(config: &NetworkConfig<SeqTypes>, chain_id: ChainId) -> Genesis {
    let epoch_height = config.config.epoch_height;
    let first_epoch = epoch_from_block_number(config.config.epoch_start_block, epoch_height);
    Genesis {
        epoch_height,

        // Dynamic state starts from the third epoch, since we need the prior epoch's root
        // to have the upgraded header with the stake table hash.
        first_epoch_with_dynamic_stake_table: EpochNumber::new(first_epoch + 2),

        stake_table: config
            .config
            .known_nodes_with_stake
            .iter()
            .map(|peer| peer.stake_table_entry.clone())
            .collect(),

        chain_id,
    }
}

/// [`Provider`] implementation wrapping a lazy [`LightClient`].
///
/// The [`LightClient`] requires a genesis to initialize itself, which we can get from the
/// [`ApiState`]. However, the [`Provider`] instance must be provided to the API data source at
/// initialization time, while the [`ApiState`] is only initialized lazily. This is a provider
/// implementation which is itself initialized lazily: [`Provider::fetch`] calls will time out until
/// the underlying [`ApiState`] is fully initialized, at which point this provider will start
/// serving fetches using the [`LightClient`].
///
/// A context that already runs a light client ([`ApiContext::light_client`]) shares it, so
/// fetches reuse its verified cache and no second database is opened on its path. The database
/// is therefore opened lazily as well; if that fails, the fetch returns `None` and the next fetch
/// tries again.
#[derive(Derivative)]
#[derivative(Debug(bound = ""))]
pub(crate) struct LightClientProvider {
    light_client: OnceCell<Arc<NodeLightClient>>,
    state: ApiState,
    client: FallbackClient<QueryServiceClient>,
    metrics: OnceLock<Box<dyn Metrics>>,
    opt: LightClientOptions,
    db_opt: LightClientDbOptions,
}

impl LightClientProvider {
    fn new(
        peers: impl IntoIterator<Item = Url>,
        state: ApiState,
        opt: LightClientOptions,
        db_opt: LightClientDbOptions,
    ) -> anyhow::Result<Self> {
        let client = FallbackClient::new(peers.into_iter().map(QueryServiceClient::new).collect())?;
        Ok(Self {
            light_client: OnceCell::new(),
            state,
            client,
            metrics: OnceLock::new(),
            opt,
            db_opt,
        })
    }

    /// The registry is created with the query data source, which needs this provider first.
    /// The light client is built on the first fetch, after the node context exists, and the
    /// context is created after this is called.
    pub(crate) fn set_metrics(&self, metrics: Box<dyn Metrics>) {
        self.metrics.set(metrics).ok();
    }

    pub(crate) async fn light_client(&self) -> Option<&Arc<NodeLightClient>> {
        self.light_client
            .get_or_try_init(|| self.init())
            .await
            .inspect_err(|err| {
                tracing::warn!(
                    "light client provider unavailable, retrying on the next fetch: {err:#}"
                )
            })
            .ok()
    }

    async fn init(&self) -> anyhow::Result<Arc<NodeLightClient>> {
        let ctx = self.state.context().await;
        if let Some(light_client) = ctx.light_client() {
            return Ok(light_client);
        }
        let db = self
            .db_opt
            .clone()
            .connect()
            .await
            .context("opening the light client database")?;
        // Registered after the database opens, since an init retried after a failed open would
        // register the same metrics again and panic.
        let metrics = match self.metrics.get() {
            Some(metrics) => LightClientMetrics::new(&**metrics),
            None => LightClientMetrics::default(),
        };
        let chain_id = ctx.node_state().genesis_chain_config.chain_id;
        let genesis = light_client_genesis(&ctx.network_config(), chain_id);
        Ok(Arc::new(
            LightClient::from_genesis_with_options(
                db,
                self.client.clone(),
                genesis,
                self.opt.clone(),
            )
            .with_metrics(metrics),
        ))
    }
}

#[async_trait]
impl<T> Provider<SeqTypes, T> for LightClientProvider
where
    T: fetching::Request<SeqTypes> + 'static,
    NodeLightClient: Provider<SeqTypes, T>,
{
    async fn fetch(&self, req: T) -> Option<T::Response> {
        self.light_client().await?.fetch(req).await
    }
}

#[cfg(any(test, feature = "testing"))]
pub mod test_helpers {
    use std::{
        cmp::max,
        collections::HashSet,
        sync::atomic::{AtomicU32, Ordering},
        time::Duration,
    };

    use alloy::{
        network::EthereumWallet,
        primitives::{Address, U256, utils::parse_ether},
        providers::{Provider, ProviderBuilder, ext::AnvilApi},
        signers::local::PrivateKeySigner,
    };
    use committable::{Commitment, Committable};
    use espresso_contract_deployer::{
        Contract, Contracts, DEFAULT_EXIT_ESCROW_PERIOD_SECONDS, StakeTableUpgrade,
        builder::DeployerArgsBuilder, network_config::light_client_genesis_from_stake_table,
        upgrade_stake_table,
    };
    use espresso_types::{
        NamespaceId, TEST_UPGRADE, ValidatedState,
        v0::traits::{NullEventConsumer, PersistenceOptions, SequencerPersistence, StateCatchup},
    };
    use futures::{
        future::{FutureExt, join_all, try_join_all},
        stream::{Stream, StreamExt},
    };
    use hotshot_contract_adapter::stake_table::StakeTableContractVersion;
    use hotshot_metrics::NoMetrics;
    use hotshot_types::{
        event::LeafInfo, light_client::LCV3StateSignatureRequestBody,
        new_protocol::CoordinatorEvent,
    };
    use http_client::{Client, error::ClientErr};
    use itertools::izip;
    use jf_merkle_tree_compat::{MerkleCommitment, MerkleTreeScheme};
    use staking_cli::{
        SlhDsaProof, Transaction as StakingTransaction,
        demo::{DelegationConfig, StakingTransactions},
    };
    use tempfile::TempDir;
    use test_utils::reserve_tcp_port;
    use tokio::time::sleep;
    use vbs::version::StaticVersion;
    use versions::{EPOCH_VERSION, NEW_PROTOCOL_VERSION, Upgrade};

    use super::*;
    use crate::{
        api::data_source::testing::TestableSequencerDataSource,
        catchup::{NullStateCatchup, ParallelStateCatchup, StatePeers},
        persistence::no_storage,
        testing::{
            TestConfig, TestConfigBuilder, decided_leaves, deploy_stake_table,
            wait_for_decide_on_handle, wait_for_epochs,
        },
    };

    pub const STAKE_TABLE_CAPACITY_FOR_TEST: usize = 10;

    /// One storage per node, and each node's persistence options on it.
    pub async fn node_storage<D: TestableSequencerDataSource, const NUM_NODES: usize>()
    -> (Vec<D::Storage>, [D::Options; NUM_NODES]) {
        let storage = join_all((0..NUM_NODES).map(|_| D::create_storage())).await;
        let persistence = std::array::from_fn(|i| D::persistence_options(&storage[i]));
        (storage, persistence)
    }

    pub struct TestNetwork<P: PersistenceOptions, const NUM_NODES: usize> {
        pub server: SequencerContext<P::Persistence>,
        pub peers: Vec<SequencerContext<P::Persistence>>,
        pub cfg: TestConfig<{ NUM_NODES }>,
        // todo (abdul): remove this when fs storage is removed
        pub temp_dir: Option<TempDir>,
        pub contracts: Option<Contracts>,
        /// Deferred node indices not yet started (see [`Self::start_deferred_node`]).
        deferred: Vec<usize>,
        genesis_states: Vec<ValidatedState>,
        /// Node 0's API, if nodes use it for catchup (see [`with_api_catchup`]).
        api_catchup: Option<Url>,
    }

    pub struct TestNetworkConfig<const NUM_NODES: usize, P, C>
    where
        P: PersistenceOptions,
        C: StateCatchup + 'static,
    {
        state: [ValidatedState; NUM_NODES],
        persistence: [P; NUM_NODES],
        catchup: [C; NUM_NODES],
        network_config: TestConfig<{ NUM_NODES }>,
        api_config: Options,
        contracts: Option<Contracts>,
        initial_token_supply: Option<U256>,
        deferred_start: Vec<usize>,
        api_catchup: bool,
    }

    impl<const NUM_NODES: usize, P, C> TestNetworkConfig<{ NUM_NODES }, P, C>
    where
        P: PersistenceOptions,
        C: StateCatchup + 'static,
    {
        pub fn states(&self) -> [ValidatedState; NUM_NODES] {
            self.state.clone()
        }

        fn has_stake_table(&self) -> bool {
            self.state[0]
                .chain_config
                .resolve()
                .is_some_and(|cf| cf.stake_table_contract.is_some())
        }

        /// The new protocol reads every committee after genesis from the
        /// stake table contract, so a 0.6+ network needs one even when the
        /// test doesn't care about staking.
        async fn deploy_default_stake_table(&mut self) {
            let (state, contracts) = deploy_pos(
                &self.network_config,
                self.state[0].clone(),
                self.initial_token_supply,
                DelegationConfig::MultipleDelegators,
                StakeTableContractVersion::V3,
                &(0..NUM_NODES).collect::<Vec<_>>(),
            )
            .await
            .expect("failed to deploy the stake table");
            self.state = std::array::from_fn(|_| state.clone());
            self.contracts = Some(contracts);
        }
    }

    #[derive(Clone)]
    pub struct TestNetworkConfigBuilder<const NUM_NODES: usize, P, C>
    where
        P: PersistenceOptions,
        C: StateCatchup + 'static,
    {
        state: [ValidatedState; NUM_NODES],
        persistence: Option<[P; NUM_NODES]>,
        catchup: Option<[C; NUM_NODES]>,
        api_config: Option<Options>,
        network_config: Option<TestConfig<{ NUM_NODES }>>,
        contracts: Option<Contracts>,
        initial_token_supply: Option<U256>,
        deferred_start: Vec<usize>,
        api_catchup: bool,
    }

    impl Default for TestNetworkConfigBuilder<5, no_storage::Options, NullStateCatchup> {
        fn default() -> Self {
            TestNetworkConfigBuilder {
                state: std::array::from_fn(|_| ValidatedState::default()),
                persistence: Some([no_storage::Options; 5]),
                catchup: Some(std::array::from_fn(|_| NullStateCatchup::default())),
                network_config: None,
                api_config: None,
                contracts: None,
                initial_token_supply: None,
                deferred_start: Vec::new(),
                api_catchup: true,
            }
        }
    }

    impl<const NUM_NODES: usize>
        TestNetworkConfigBuilder<{ NUM_NODES }, no_storage::Options, NullStateCatchup>
    {
        pub fn with_num_nodes()
        -> TestNetworkConfigBuilder<{ NUM_NODES }, no_storage::Options, NullStateCatchup> {
            TestNetworkConfigBuilder {
                state: std::array::from_fn(|_| ValidatedState::default()),
                persistence: Some([no_storage::Options; { NUM_NODES }]),
                catchup: Some(std::array::from_fn(|_| NullStateCatchup::default())),
                network_config: None,
                api_config: None,
                contracts: None,
                initial_token_supply: None,
                deferred_start: Vec::new(),
                api_catchup: true,
            }
        }
    }

    impl<const NUM_NODES: usize, P, C> TestNetworkConfigBuilder<{ NUM_NODES }, P, C>
    where
        P: PersistenceOptions,
        C: StateCatchup + 'static,
    {
        pub fn states(mut self, state: [ValidatedState; NUM_NODES]) -> Self {
            self.state = state;
            self
        }

        /// The chain config node 0 starts from.
        pub fn chain_config(&self) -> ChainConfig {
            self.state[0]
                .chain_config
                .resolve()
                .expect("node 0 starts from a full chain config")
        }

        pub fn initial_token_supply(mut self, supply: U256) -> Self {
            self.initial_token_supply = Some(supply);
            self
        }

        pub fn persistences<NP: PersistenceOptions>(
            self,
            persistence: [NP; NUM_NODES],
        ) -> TestNetworkConfigBuilder<{ NUM_NODES }, NP, C> {
            TestNetworkConfigBuilder {
                state: self.state,
                catchup: self.catchup,
                network_config: self.network_config,
                api_config: self.api_config,
                persistence: Some(persistence),
                contracts: self.contracts,
                initial_token_supply: self.initial_token_supply,
                deferred_start: self.deferred_start,
                api_catchup: self.api_catchup,
            }
        }

        pub fn api_config(mut self, api_config: Options) -> Self {
            self.api_config = Some(api_config);
            self
        }

        pub fn catchups<NC: StateCatchup + 'static>(
            self,
            catchup: [NC; NUM_NODES],
        ) -> TestNetworkConfigBuilder<{ NUM_NODES }, P, NC> {
            TestNetworkConfigBuilder {
                state: self.state,
                catchup: Some(catchup),
                network_config: self.network_config,
                api_config: self.api_config,
                persistence: self.persistence,
                contracts: self.contracts,
                initial_token_supply: self.initial_token_supply,
                deferred_start: self.deferred_start,
                api_catchup: self.api_catchup,
            }
        }

        /// Defers starting the nodes at the given (trailing) indices; they
        /// join later via [`TestNetwork::start_deferred_node`].
        pub fn deferred_start(mut self, indices: &[usize]) -> Self {
            self.deferred_start = indices.to_vec();
            self
        }

        /// Leaves node 0's API out of every node's catchup providers, for tests
        /// of a specific catchup route. A node then catches up only through
        /// its own provider, so past epoch 2 it needs one that serves leaves.
        pub fn without_api_catchup(mut self) -> Self {
            self.api_catchup = false;
            self
        }

        pub fn network_config(mut self, network_config: TestConfig<{ NUM_NODES }>) -> Self {
            self.network_config = Some(network_config);
            self
        }

        /// See [`TestConfig::set_genesis_chain_config`]. Call after `network_config`.
        pub fn genesis_chain_config(mut self, chain_config: ChainConfig) -> Self {
            self.network_config
                .as_mut()
                .expect("network_config is required")
                .set_genesis_chain_config(chain_config);
            self
        }

        pub fn contracts(mut self, contracts: Contracts) -> Self {
            self.contracts = Some(contracts);
            self
        }

        /// Setup for POS testing. Deploys contracts and adds the
        /// stake table address to state. Must be called before `build()`.
        pub async fn pos_hook(
            self,
            delegation_config: DelegationConfig,
            stake_table_version: StakeTableContractVersion,
            upgrade: Upgrade,
        ) -> anyhow::Result<Self> {
            let registered: Vec<usize> = (0..NUM_NODES).collect();
            self.pos_hook_with_registered(
                delegation_config,
                stake_table_version,
                upgrade,
                &registered,
            )
            .await
        }

        /// Like [`Self::pos_hook`], but registers only the validators at the
        /// `registered` node indices on the stake table contract. The other
        /// nodes still run from genesis (which seeds the first two epochs)
        /// and can be registered mid-test via [`register_validators`].
        pub async fn pos_hook_with_registered(
            self,
            delegation_config: DelegationConfig,
            stake_table_version: StakeTableContractVersion,
            upgrade: Upgrade,
            registered: &[usize],
        ) -> anyhow::Result<Self> {
            if upgrade.base < EPOCH_VERSION && upgrade.target < EPOCH_VERSION {
                panic!("given version does not require pos deployment");
            };

            let network_config = self
                .network_config
                .as_ref()
                .expect("network_config is required");
            let (state, contracts) = deploy_pos(
                network_config,
                self.state[0].clone(),
                self.initial_token_supply,
                delegation_config,
                stake_table_version,
                registered,
            )
            .await?;
            Ok(self
                .states(std::array::from_fn(|_| state.clone()))
                .contracts(contracts))
        }

        pub fn build(self) -> TestNetworkConfig<{ NUM_NODES }, P, C> {
            TestNetworkConfig {
                state: self.state,
                persistence: self.persistence.unwrap(),
                catchup: self.catchup.unwrap(),
                network_config: self.network_config.unwrap(),
                api_config: self.api_config.unwrap(),
                contracts: self.contracts,
                initial_token_supply: self.initial_token_supply,
                deferred_start: self.deferred_start,
                api_catchup: self.api_catchup,
            }
        }
    }

    impl<P: PersistenceOptions, const NUM_NODES: usize> TestNetwork<P, { NUM_NODES }> {
        pub async fn new<C: StateCatchup + 'static>(
            cfg: TestNetworkConfig<{ NUM_NODES }, P, C>,
            upgrade: versions::Upgrade,
        ) -> Self {
            let mut cfg = cfg;
            if upgrade.base >= NEW_PROTOCOL_VERSION && !cfg.has_stake_table() {
                cfg.deploy_default_stake_table().await;
            }
            // add default storage if none is provided as query module is now required
            let mut opt = cfg.api_config.clone();
            let temp_dir = if opt.storage_fs.is_none() && opt.storage_sql.is_none() {
                let temp_dir = tempfile::tempdir().unwrap();
                opt = opt.query_fs(
                    Default::default(),
                    crate::persistence::fs::Options::new(temp_dir.path().to_path_buf()),
                );
                Some(temp_dir)
            } else {
                None
            };

            let deferred = cfg.deferred_start.clone();
            let genesis_states = cfg.state.to_vec();
            let api_catchup: Option<Url> = cfg.api_catchup.then(|| {
                format!("http://localhost:{}", opt.http.port)
                    .parse()
                    .unwrap()
            });
            assert!(
                deferred.len() < NUM_NODES,
                "node 0 runs the API server and cannot be deferred"
            );
            assert_eq!(
                deferred,
                (NUM_NODES - deferred.len()..NUM_NODES).collect::<Vec<_>>(),
                "deferred_start must be the trailing indices so `node(i)` stays aligned"
            );

            let mut nodes = join_all(
                izip!(cfg.state, cfg.persistence, cfg.catchup)
                    .enumerate()
                    .filter(|(i, _)| !deferred.contains(i))
                    .map(|(i, (state, persistence, state_peers))| {
                        let state_peers = with_api_catchup(state_peers, api_catchup.as_ref());
                        let opt = opt.clone();
                        let cfg = &cfg.network_config;
                        let upgrades_map = cfg.upgrades();
                        async move {
                            if i == 0 {
                                opt.serve(|metrics, consumer, storage, _| {
                                    let cfg = cfg.clone();
                                    async move {
                                        Ok(cfg
                                            .init_node(
                                                0,
                                                state,
                                                persistence,
                                                Some(state_peers),
                                                storage,
                                                &*metrics,
                                                STAKE_TABLE_CAPACITY_FOR_TEST,
                                                consumer,
                                                upgrade,
                                                upgrades_map,
                                            )
                                            .await)
                                    }
                                    .boxed()
                                })
                                .await
                                .unwrap()
                            } else {
                                cfg.init_node(
                                    i,
                                    state,
                                    persistence,
                                    Some(state_peers),
                                    None,
                                    &NoMetrics,
                                    STAKE_TABLE_CAPACITY_FOR_TEST,
                                    NullEventConsumer,
                                    upgrade,
                                    upgrades_map,
                                )
                                .await
                            }
                        }
                        .boxed()
                    }),
            )
            .await;

            for ctx in &nodes {
                ctx.start_consensus().await;
            }

            let server = nodes.remove(0);
            let peers = nodes;

            Self {
                server,
                peers,
                cfg: cfg.network_config,
                temp_dir,
                contracts: cfg.contracts,
                deferred,
                genesis_states,
                api_catchup,
            }
        }

        /// Initializes and starts a node deferred at construction (see
        /// [`TestNetworkConfigBuilder::deferred_start`]), in ascending index
        /// order; the node is then reachable via [`Self::node`] as usual.
        pub async fn start_deferred_node<C: StateCatchup + 'static>(
            &mut self,
            i: usize,
            state: ValidatedState,
            persistence: P,
            catchup: C,
            upgrade: versions::Upgrade,
        ) -> &SequencerContext<P::Persistence> {
            assert_eq!(
                self.deferred.first(),
                Some(&i),
                "deferred nodes must be started in ascending index order"
            );
            self.deferred.remove(0);

            let ctx = self
                .init_and_start(i, state, persistence, catchup, upgrade)
                .await;
            self.peers.push(ctx);
            self.peers.last().unwrap()
        }

        /// Shuts the node at index `i` down and reinitializes it from the
        /// network's current configuration, picking up any rotated consensus
        /// keys or coordinator address (see [`TestConfig::set_consensus_keys`]
        /// and [`TestConfig::set_coordinator_addr`]). Node 0 hosts the query
        /// API and cannot be restarted this way.
        pub async fn restart_node<C: StateCatchup + 'static>(
            &mut self,
            i: usize,
            state: ValidatedState,
            persistence: P,
            catchup: C,
            upgrade: versions::Upgrade,
        ) -> &SequencerContext<P::Persistence> {
            self.stop_node(i).await;
            self.start_stopped_node(i, state, persistence, catchup, upgrade)
                .await
        }

        /// Shuts the node at index `i` down, leaving it stopped until
        /// [`Self::start_stopped_node`]. Node 0 hosts the query API and cannot
        /// be stopped this way.
        pub async fn stop_node(&mut self, i: usize) {
            assert_ne!(i, 0, "node 0 runs the API server and cannot be restarted");
            assert!(
                !self.deferred.contains(&i),
                "node {i} was deferred and has not been started yet"
            );
            self.peers[i - 1].shut_down().await;
            // The restarted node may rebind the very coordinator port it
            // just released, but `shut_down` cannot await the listener drop:
            // aborted tasks holding network senders keep it alive. Poll
            // until the address is actually bindable again.
            let addr = self.cfg.coordinator_addr(i).to_string();
            timeout(Duration::from_secs(60), async {
                while std::net::TcpListener::bind(&addr).is_err() {
                    sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .expect("shut-down node did not release its coordinator port");
        }

        /// Reinitializes a node shut down by [`Self::stop_node`] from the
        /// network's current configuration and starts consensus on it.
        pub async fn start_stopped_node<C: StateCatchup + 'static>(
            &mut self,
            i: usize,
            state: ValidatedState,
            persistence: P,
            catchup: C,
            upgrade: versions::Upgrade,
        ) -> &SequencerContext<P::Persistence> {
            let ctx = self
                .init_and_start(i, state, persistence, catchup, upgrade)
                .await;
            self.peers[i - 1] = ctx;
            &self.peers[i - 1]
        }

        /// The state node `i` started from, for bringing it back from genesis.
        pub fn genesis_state(&self, i: usize) -> ValidatedState {
            self.genesis_states[i].clone()
        }

        /// Initializes node `i` from the network's current configuration and
        /// starts consensus on it, the same way construction does.
        async fn init_and_start<C: StateCatchup + 'static>(
            &self,
            i: usize,
            state: ValidatedState,
            persistence: P,
            catchup: C,
            upgrade: versions::Upgrade,
        ) -> SequencerContext<P::Persistence> {
            let ctx = self
                .cfg
                .init_node(
                    i,
                    state,
                    persistence,
                    Some(with_api_catchup(catchup, self.api_catchup.as_ref())),
                    None,
                    &NoMetrics,
                    STAKE_TABLE_CAPACITY_FOR_TEST,
                    NullEventConsumer,
                    upgrade,
                    self.cfg.upgrades(),
                )
                .await;
            ctx.start_consensus().await;
            ctx
        }

        pub async fn stop_consensus(&mut self) {
            self.server.shutdown_consensus().await;

            for ctx in &mut self.peers {
                ctx.shutdown_consensus().await;
            }
        }

        /// The context of the node at index `i` (node 0 is the API server).
        pub fn node(&self, i: usize) -> &SequencerContext<P::Persistence> {
            if i == 0 {
                &self.server
            } else {
                &self.peers[i - 1]
            }
        }
    }

    /// Adds node 0's API, if given, as a catchup provider alongside `catchup`. From epoch 3 the
    /// new protocol fetches epoch root leaves through catchup, so a node without storage or state
    /// peers would otherwise wedge at the first epoch boundary. Both providers are queried at
    /// once, so a test of `catchup` itself must leave the API out.
    fn with_api_catchup(
        catchup: impl StateCatchup + 'static,
        api_url: Option<&Url>,
    ) -> ParallelStateCatchup {
        let mut providers: Vec<Arc<dyn StateCatchup>> = vec![Arc::new(catchup)];
        if let Some(url) = api_url {
            providers.push(Arc::new(StatePeers::<SequencerApiVersion>::from_urls(
                vec![url.clone()],
                Default::default(),
                Duration::from_secs(2),
                &NoMetrics,
            )));
        }
        ParallelStateCatchup::new(&providers, Duration::from_secs(5))
    }

    /// Deploys the stake table (with a mock light client) sized to the
    /// network's epochs, registers the validators at `registered`, and
    /// returns `state` with the contract in its chain config and a zero base
    /// fee, so no test pays for `FeeState` catchup.
    async fn deploy_pos<const NUM_NODES: usize>(
        network_config: &TestConfig<NUM_NODES>,
        state: ValidatedState,
        initial_token_supply: Option<U256>,
        delegation_config: DelegationConfig,
        stake_table_version: StakeTableContractVersion,
        registered: &[usize],
    ) -> anyhow::Result<(ValidatedState, Contracts)> {
        let l1_url = network_config.l1_url();
        let signer = network_config.signer();
        let deployer = ProviderBuilder::new()
            .wallet(EthereumWallet::from(signer.clone()))
            .connect_http(l1_url.clone());

        let blocks_per_epoch = network_config.hotshot_config().epoch_height;
        let epoch_start_block = network_config.hotshot_config().epoch_start_block;
        let (genesis_state, genesis_stake) = light_client_genesis_from_stake_table(
            &network_config.hotshot_config().hotshot_stake_table(),
            STAKE_TABLE_CAPACITY_FOR_TEST,
        )
        .unwrap();

        let mut contracts = Contracts::new();
        let args = DeployerArgsBuilder::default()
            .deployer(deployer.clone())
            .rpc_url(l1_url.clone())
            .mock_light_client(true)
            .genesis_lc_state(genesis_state)
            .genesis_st_state(genesis_stake)
            .blocks_per_epoch(blocks_per_epoch)
            .epoch_start_block(epoch_start_block)
            .exit_escrow_period(U256::from(max(
                blocks_per_epoch * 15 + 100,
                DEFAULT_EXIT_ESCROW_PERIOD_SECONDS,
            )))
            .multisig_pauser(signer.address())
            .token_name("Espresso".to_string())
            .token_symbol("ESP".to_string())
            .initial_token_supply(initial_token_supply.unwrap_or(U256::from(100000u64)))
            .ops_timelock_delay(U256::from(0))
            .ops_timelock_admin(signer.address())
            .ops_timelock_proposers(vec![signer.address()])
            .ops_timelock_executors(vec![signer.address()])
            .safe_exit_timelock_delay(U256::from(10))
            .safe_exit_timelock_admin(signer.address())
            .safe_exit_timelock_proposers(vec![signer.address()])
            .safe_exit_timelock_executors(vec![signer.address()])
            .build()
            .unwrap();

        deploy_stake_table(&args, stake_table_version, &mut contracts)
            .await
            .context("failed to deploy contracts")?;

        let stake_table_address = contracts
            .address(Contract::StakeTableProxy)
            .expect("StakeTableProxy address not found");

        StakingTransactions::create(
            l1_url.clone(),
            &deployer,
            stake_table_address,
            network_config.staking_key_sets(registered),
            None,
            delegation_config,
        )
        .await
        .expect("stake table setup failed")
        .apply_all()
        .await
        .expect("send all txns failed");

        // Stake table updates are read at the finalized L1 block, so keep L1
        // finalizing even when no transactions are sent.
        if let Some(anvil) = network_config.anvil() {
            anvil
                .anvil_set_interval_mining(1)
                .await
                .expect("interval mining");
        }

        let chain_config = ChainConfig {
            base_fee: 0.into(),
            stake_table_contract: Some(stake_table_address),
            ..state.chain_config.resolve().unwrap_or_default()
        };
        let state = ValidatedState {
            chain_config: chain_config.into(),
            ..state
        };
        Ok((state, contracts))
    }

    /// Registers and delegates to a batch of new validators mid-run, funding
    /// their L1 accounts from the network's deployer signer.
    pub async fn register_validators<const NUM_NODES: usize>(
        cfg: &TestConfig<NUM_NODES>,
        stake_table: Address,
        indices: &[usize],
        delegation_config: DelegationConfig,
    ) -> anyhow::Result<()> {
        let deployer = ProviderBuilder::new()
            .wallet(EthereumWallet::from(cfg.signer()))
            .connect_http(cfg.l1_url());
        StakingTransactions::create(
            cfg.l1_url(),
            &deployer,
            stake_table,
            cfg.staking_key_sets(indices),
            None,
            delegation_config,
        )
        .await?
        .apply_all()
        .await?;
        Ok(())
    }

    /// Deregisters the validators at the given node indices, each exit sent
    /// from that validator's own funded provider.
    pub async fn deregister_validators<const NUM_NODES: usize>(
        cfg: &TestConfig<NUM_NODES>,
        stake_table: Address,
        indices: &[usize],
    ) -> anyhow::Result<()> {
        let providers = cfg.validator_providers();
        for &i in indices {
            let (address, provider) = &providers[i];
            let receipt = StakingTransaction::DeregisterValidator { stake_table }
                .send(provider)
                .await?
                .get_receipt()
                .await?;
            anyhow::ensure!(
                receipt.status(),
                "deregistration of validator {i} ({address}) reverted"
            );
        }
        Ok(())
    }

    /// Upgrades the stake table proxy recorded in `contracts` to StakeTableV4, as its owner.
    pub async fn upgrade_stake_table_to_v4<const NUM_NODES: usize>(
        cfg: &TestConfig<NUM_NODES>,
        contracts: &mut Contracts,
    ) -> anyhow::Result<()> {
        let owner = ProviderBuilder::new()
            .wallet(EthereumWallet::from(cfg.signer()))
            .connect_http(cfg.l1_url());
        upgrade_stake_table(owner, contracts, StakeTableUpgrade::V4).await?;
        Ok(())
    }

    /// Registers, on a stake table upgraded to StakeTableV4, the keys the validators at
    /// `indices` need beside their BLS keys for the upgrade to `SLH_DSA_VERSION`: each node's
    /// SLH-DSA key, sent from its validator's own account.
    pub async fn register_signing_keys<const NUM_NODES: usize>(
        cfg: &TestConfig<NUM_NODES>,
        stake_table: Address,
        indices: &[usize],
    ) -> anyhow::Result<()> {
        let providers = cfg.validator_providers();
        try_join_all(indices.iter().map(|&i| {
            let (account, provider) = &providers[i];
            async move {
                let key = cfg
                    .slh_dsa_key(i)
                    .with_context(|| format!("node {i} holds no SLH-DSA secret"))?;
                let receipt = StakingTransaction::UpdateSlhDsaKey {
                    stake_table,
                    slh_dsa: SlhDsaProof::create(*account, key)?,
                }
                .send(provider)
                .await?
                .get_receipt()
                .await?;
                anyhow::ensure!(
                    receipt.status(),
                    "SLH-DSA key registration of validator {i} ({account}) reverted"
                );
                anyhow::Ok(())
            }
        }))
        .await?;
        Ok(())
    }

    /// Funds a fresh delegator account (ETH via anvil, ESP from the deployer)
    /// and delegates `amount` to `validator`. Returns the delegator's provider
    /// so the test can later undelegate.
    pub async fn delegate_new<const NUM_NODES: usize>(
        cfg: &TestConfig<NUM_NODES>,
        token: Address,
        stake_table: Address,
        validator: Address,
        amount: U256,
    ) -> anyhow::Result<impl Provider + Clone + use<NUM_NODES>> {
        let deployer = ProviderBuilder::new()
            .wallet(EthereumWallet::from(cfg.signer()))
            .connect_http(cfg.l1_url());
        let signer = PrivateKeySigner::random();
        let delegator = signer.address();
        let provider = ProviderBuilder::new()
            .wallet(EthereumWallet::from(signer))
            .connect_http(cfg.l1_url());

        deployer
            .anvil_set_balance(delegator, parse_ether("10").unwrap())
            .await?;
        let funding = StakingTransaction::Transfer {
            token,
            to: delegator,
            amount,
        }
        .send(&deployer)
        .await?
        .get_receipt()
        .await?;
        anyhow::ensure!(funding.status(), "ESP transfer to delegator reverted");

        for tx in [
            StakingTransaction::Approve {
                token,
                spender: stake_table,
                amount,
            },
            StakingTransaction::Delegate {
                stake_table,
                validator,
                amount,
            },
        ] {
            let receipt = tx.send(&provider).await?.get_receipt().await?;
            anyhow::ensure!(receipt.status(), "delegator transaction reverted");
        }
        Ok(provider)
    }

    /// Waits epoch by epoch, starting at `start_epoch`, until the committee
    /// reported by `node/validators/{epoch}` satisfies `pred`. Returns the
    /// first matching epoch and its committee; panics after `max_epochs`
    /// epochs without a match.
    pub async fn wait_for_committee(
        client: &Client<ClientErr, SequencerApiVersion>,
        events: &mut (impl Stream<Item = CoordinatorEvent<SeqTypes>> + Unpin),
        epoch_height: u64,
        start_epoch: u64,
        max_epochs: u64,
        pred: impl Fn(&AuthenticatedValidatorMap) -> bool,
    ) -> (u64, AuthenticatedValidatorMap) {
        let mut last = None;
        for epoch in start_epoch..start_epoch + max_epochs {
            wait_for_epochs(events, epoch_height, epoch).await;
            let validators = client
                .get::<AuthenticatedValidatorMap>(&format!("node/validators/{epoch}"))
                .send()
                .await
                .expect("validators for a decided epoch");
            if pred(&validators) {
                return (epoch, validators);
            }
            last = Some((epoch, validators));
        }
        let last =
            last.map(|(epoch, validators)| (epoch, validators.keys().copied().collect::<Vec<_>>()));
        panic!(
            "committee predicate not satisfied within {max_epochs} epochs starting at \
             {start_epoch}; last committee: {last:?}"
        );
    }

    /// The L1 accounts of the validators at the given node indices.
    pub fn staking_addresses<const NUM_NODES: usize>(
        cfg: &TestConfig<NUM_NODES>,
        indices: &[usize],
    ) -> HashSet<Address> {
        cfg.staking_key_sets(indices)
            .iter()
            .map(|keys| keys.signer.address())
            .collect()
    }

    /// Predicate for [`wait_for_committee`]: the committee is exactly the
    /// expected set of validator accounts.
    pub fn committee_is(expected: HashSet<Address>) -> impl Fn(&AuthenticatedValidatorMap) -> bool {
        move |validators| validators.keys().copied().collect::<HashSet<_>>() == expected
    }

    /// Asserts the node is live: it must advance `epochs_ahead` epochs (at
    /// least 1) past its current decided epoch, and, when the chain runs the
    /// self-building new protocol, sequence a newly submitted transaction.
    /// Inclusion is not asserted on legacy versions because the test-only
    /// legacy builder stops producing non-empty blocks after roughly a
    /// hundred views, independent of any stake table activity.
    pub async fn assert_node_live<P: SequencerPersistence>(
        node: &SequencerContext<P>,
        epoch_height: u64,
        epochs_ahead: u64,
    ) {
        assert!(epochs_ahead > 0, "epochs_ahead must be at least 1");
        let mut events = node.event_stream();
        let leaf = node.decided_leaf().await;
        let current = leaf
            .epoch(epoch_height)
            .map(|epoch| epoch.u64())
            .unwrap_or_default();
        // `wait_for_epochs` returns on the first epoch strictly greater than
        // its target.
        wait_for_epochs(&mut events, epoch_height, current + epochs_ahead - 1).await;

        if node.decided_leaf().await.block_header().version() < versions::NEW_PROTOCOL_VERSION {
            tracing::info!("legacy version: skipping transaction-inclusion liveness check");
            return;
        }
        // Detect inclusion via the header's namespace table: the namespace is
        // unique to this call, and decide events at 0.6 do not always carry
        // payloads.
        static NAMESPACE_COUNTER: AtomicU32 = AtomicU32::new(10_101);
        let namespace = NamespaceId::from(NAMESPACE_COUNTER.fetch_add(1, Ordering::Relaxed));
        let tx = Transaction::new(namespace, vec![7; 8]);
        node.submit_transaction(tx)
            .await
            .expect("live node accepts transactions");
        tokio::time::timeout(Duration::from_secs(120), async {
            loop {
                let leaf = match events.next().await.unwrap() {
                    CoordinatorEvent::NewDecide { leaf_infos, .. } => leaf_infos[0].leaf.clone(),
                    _ => continue,
                };
                if leaf
                    .block_header()
                    .ns_table()
                    .find_ns_id(&namespace)
                    .is_some()
                {
                    tracing::info!(height = leaf.height(), "transaction namespace sequenced");
                    return;
                }
            }
        })
        .await
        .expect("submitted transaction was not sequenced in time");
    }

    /// Asserts every node has decided at least `min_height`, and that nodes
    /// which have decided the same height agree on the leaf.
    pub async fn assert_nodes_agree<P: SequencerPersistence>(
        nodes: &[&SequencerContext<P>],
        min_height: u64,
    ) {
        let leaves = join_all(nodes.iter().map(|node| node.decided_leaf())).await;
        let mut by_height: std::collections::BTreeMap<u64, Commitment<Leaf2>> = Default::default();
        for (i, leaf) in leaves.iter().enumerate() {
            assert!(
                leaf.height() >= min_height,
                "node {i} decided height {} is below {min_height}",
                leaf.height()
            );
            if let Some(other) = by_height.insert(leaf.height(), leaf.commit()) {
                assert_eq!(
                    other,
                    leaf.commit(),
                    "decided-leaf divergence at height {}",
                    leaf.height()
                );
            }
        }
    }

    /// Test the status API with custom options.
    ///
    /// The `opt` function can be used to modify the [`Options`] which are used to start the server.
    /// By default, the options are the minimal required to run this test (configuring a port and
    /// enabling the status API). `opt` may add additional functionality (e.g. adding a query module
    /// to test a different initialization path) but should not remove or modify the existing
    /// functionality (e.g. removing the status module or changing the port).
    pub async fn status_test_helper(opt: impl FnOnce(Options) -> Options) {
        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let url = format!("http://localhost:{port}").parse().unwrap();
        let client: Client<ClientErr, StaticVersion<0, 1>> = Client::new(url);

        let options = opt(Options::with_port(port));
        let network_config = TestConfigBuilder::default().build();
        let config = TestNetworkConfigBuilder::default()
            .api_config(options)
            .network_config(network_config)
            .build();
        let network = TestNetwork::new(config, TEST_UPGRADE).await;
        client.connect(None).await;

        // The status API is well tested in the query service repo. Here we are just smoke testing
        // that we set it up correctly. Wait for a (non-genesis) block to be sequenced and then
        // check the success rate metrics.
        while client
            .get::<u64>("status/block-height")
            .send()
            .await
            .unwrap()
            <= 1
        {
            sleep(Duration::from_secs(1)).await;
        }
        let success_rate = client
            .get::<f64>("status/success-rate")
            .send()
            .await
            .unwrap();
        // If metrics are populating correctly, we should get a finite number. If not, we might get
        // NaN or infinity due to division by 0.
        assert!(success_rate.is_finite(), "{success_rate}");
        // We know at least some views have been successful, since we finalized a block.
        assert!(success_rate > 0.0, "{success_rate}");

        let keys: NodePublicKeys = client.get("status/keys").send().await.unwrap();
        let expected = network.server.validator_config();
        assert_eq!(keys.consensus_key, expected.public_key);
        assert_eq!(keys.state_ver_key, expected.state_public_key);
        assert_eq!(
            keys.x25519_key,
            expected.x25519_keypair.as_ref().map(|kp| kp.public_key())
        );
        assert_eq!(keys.p2p_addr, expected.p2p_addr);
        assert!(keys.p2p_addr.is_some());
        assert_eq!(keys.eth_account, None);

        let json: serde_json::Value = client.get("status/keys").send().await.unwrap();
        let bls = json["consensus_key"].as_str().unwrap();
        assert!(bls.starts_with("BLS_VER_KEY~"), "{bls}");
        let schnorr = json["state_ver_key"].as_str().unwrap();
        assert!(schnorr.starts_with("SCHNORR_VER_KEY~"), "{schnorr}");
        let x25519 = json["x25519_key"].as_str().unwrap();
        assert!(x25519.starts_with("X25519_PK~"), "{x25519}");
        assert_eq!(
            json["p2p_addr"].as_str().unwrap(),
            expected.p2p_addr.as_ref().unwrap().to_string()
        );
    }

    /// Test the submit API with custom options.
    ///
    /// The `opt` function can be used to modify the [`Options`] which are used to start the server.
    /// By default, the options are the minimal required to run this test (configuring a port and
    /// enabling the submit API). `opt` may add additional functionality (e.g. adding a query module
    /// to test a different initialization path) but should not remove or modify the existing
    /// functionality (e.g. removing the submit module or changing the port).
    pub async fn submit_test_helper(opt: impl FnOnce(Options) -> Options) {
        let txn = Transaction::new(NamespaceId::from(1_u32), vec![1, 2, 3, 4]);

        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");

        let url = format!("http://localhost:{port}").parse().unwrap();
        let client: Client<ClientErr, StaticVersion<0, 1>> = Client::new(url);

        let options = opt(Options::with_port(port).submit(Default::default()));
        let network_config = TestConfigBuilder::default().build();
        let config = TestNetworkConfigBuilder::default()
            .api_config(options)
            .network_config(network_config)
            .build();
        let network = TestNetwork::new(config, TEST_UPGRADE).await;
        let mut events = network.server.event_stream();

        client.connect(None).await;

        let hash = client
            .post("submit/submit")
            .body_json(&txn)
            .unwrap()
            .send()
            .await
            .unwrap();
        assert_eq!(txn.commit(), hash);

        // Wait for a Decide event containing transaction matching the one we sent
        wait_for_decide_on_handle(&mut events, &txn).await;
    }

    /// Test the state signature API.
    pub async fn state_signature_test_helper(opt: impl FnOnce(Options) -> Options) {
        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");

        let url = format!("http://localhost:{port}").parse().unwrap();

        let client: Client<ClientErr, StaticVersion<0, 1>> = Client::new(url);

        let options = opt(Options::with_port(port));
        let network_config = TestConfigBuilder::default().build();
        let config = TestNetworkConfigBuilder::default()
            .api_config(options)
            .network_config(network_config)
            .build();
        let network = TestNetwork::new(config, TEST_UPGRADE).await;

        let mut height: u64;
        // Wait for block >=2 appears
        // It's waiting for an extra second to make sure that the signature is generated
        loop {
            height = network.server.decided_leaf().await.height();
            sleep(std::time::Duration::from_secs(1)).await;
            if height >= 2 {
                break;
            }
        }
        // we cannot verify the signature now, because we don't know the stake table
        client
            .get::<LCV3StateSignatureRequestBody>(&format!("state-signature/block/{height}"))
            .send()
            .await
            .unwrap();
    }

    /// Test the catchup API with custom options.
    ///
    /// The `opt` function can be used to modify the [`Options`] which are used to start the server.
    /// By default, the options are the minimal required to run this test (configuring a port and
    /// enabling the catchup API). `opt` may add additional functionality (e.g. adding a query module
    /// to test a different initialization path) but should not remove or modify the existing
    /// functionality (e.g. removing the catchup module or changing the port).
    pub async fn catchup_test_helper(opt: impl FnOnce(Options) -> Options) {
        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let url = format!("http://localhost:{port}").parse().unwrap();
        let client: Client<ClientErr, StaticVersion<0, 1>> = Client::new(url);

        let options = opt(Options::with_port(port));
        let network_config = TestConfigBuilder::default().build();
        let config = TestNetworkConfigBuilder::default()
            .api_config(options)
            .network_config(network_config)
            .build();
        let network = TestNetwork::new(config, TEST_UPGRADE).await;
        client.connect(None).await;

        // Wait for a few blocks to be decided.
        let mut events = network.server.event_stream();
        loop {
            if let Some(leaf_chain) = decided_leaves(&events.next().await.unwrap())
                && leaf_chain
                    .iter()
                    .any(|LeafInfo { leaf, .. }| leaf.block_header().height() > 2)
            {
                break;
            }
        }

        // Consensus keeps running: at 0.6 stopping it drops every in-memory state. So the
        // leaf can be decided and garbage collected between reading its state and serving the
        // request; retry on a fresh undecided leaf when that happens.
        for attempt in 0.. {
            assert!(attempt < 50, "never served catchup for an undecided state");
            if try_undecided_catchup(&network, &client).await {
                return;
            }
            sleep(Duration::from_millis(100)).await;
        }
    }

    /// Checks the catchup API against the newest undecided state, or returns `false` if there
    /// is none or it went out of memory mid-check.
    async fn try_undecided_catchup<P: PersistenceOptions, const NUM_NODES: usize>(
        network: &TestNetwork<P, NUM_NODES>,
        client: &Client<ClientErr, StaticVersion<0, 1>>,
    ) -> bool {
        let undecided = network.server.consensus_handle().undecided_leaves().await;
        let Some(leaf) = undecided.iter().max_by_key(|leaf| leaf.height()) else {
            return false;
        };
        let (height, view) = (leaf.height(), leaf.view_number());
        let Some(state) = network.server.state(view).await else {
            return false;
        };

        // Undecided fee state: absent account.
        let Ok(res) = client
            .get::<AccountQueryData>(&format!(
                "catchup/{height}/{}/account/{:x}",
                view.u64(),
                Address::default()
            ))
            .send()
            .await
        else {
            return false;
        };
        assert_eq!(res.balance, U256::ZERO);
        assert_eq!(
            res.proof
                .verify(&state.fee_merkle_tree.commitment())
                .unwrap(),
            U256::ZERO,
        );

        // Undecided block state.
        let Ok(res) = client
            .get::<BlocksFrontier>(&format!("catchup/{height}/{}/blocks", view.u64()))
            .send()
            .await
        else {
            return false;
        };
        let root = &state.block_merkle_tree.commitment();
        BlockMerkleTree::verify(root, root.size() - 1, res)
            .unwrap()
            .unwrap();
        true
    }
}

#[cfg(test)]
mod api_tests {
    use std::{fmt::Debug, marker::PhantomData};

    use committable::Committable;
    use data_source::testing::TestableSequencerDataSource;
    use espresso_types::{
        Header, Leaf2, NamespaceId, NamespaceProofQueryData, TEST_UPGRADE, ValidatedState,
        traits::{EventConsumer, PersistenceOptions},
    };
    use futures::{future, stream::StreamExt};
    use hotshot_query_service::availability::{
        AvailabilityDataSource, BlockQueryData, VidCommonQueryData,
    };
    use hotshot_types::{
        data::{
            DaProposal2, EpochNumber, QuorumProposal2, QuorumProposalWrapper, VidCommitment,
            VidDisperseShare, ns_table::parse_ns_table, vid_disperse::AvidmGf2DisperseShare,
        },
        event::LeafInfo,
        message::Proposal,
        simple_certificate::{CertificatePair, QuorumCertificate2},
        traits::{
            EncodeBytes,
            signature_key::{SchemeId, SignatureKey},
        },
        utils::EpochTransitionIndicator,
        vid::avidm_gf2::{AvidmGf2Scheme, init_avidm_gf2_param},
    };
    use http_client::{Client, error::ClientErr};
    use test_helpers::{
        TestNetwork, TestNetworkConfigBuilder, catchup_test_helper, state_signature_test_helper,
        status_test_helper, submit_test_helper,
    };
    use test_utils::reserve_tcp_port;
    use vbs::version::StaticVersion;
    use versions::NEW_PROTOCOL_VERSION;

    use super::{update::ApiEventConsumer, *};
    use crate::{
        persistence::sql::DECIDE_GAP_FILL_HORIZON,
        testing::{TestConfigBuilder, bls_signed_vid_share, wait_for_decide_on_handle},
    };

    #[rstest_reuse::template]
    #[rstest::rstest]
    #[case::postgres(PhantomData::<crate::api::sql::postgres::DataSource>)]
    #[case::sqlite(PhantomData::<crate::api::sql::sqlite::DataSource>)]
    #[case::fs(PhantomData::<crate::api::fs::DataSource>)]
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    pub fn testable_sequencer_data_source<D: TestableSequencerDataSource>(
        #[case] _d: PhantomData<D>,
    ) {
    }

    #[rstest_reuse::apply(testable_sequencer_data_source)]
    pub(crate) async fn submit_test_with_query_module<D: TestableSequencerDataSource>(
        _d: PhantomData<D>,
    ) {
        let storage = D::create_storage().await;
        submit_test_helper(|opt| D::options(&storage, opt)).await
    }

    #[rstest_reuse::apply(testable_sequencer_data_source)]
    pub(crate) async fn status_test_with_query_module<D: TestableSequencerDataSource>(
        _d: PhantomData<D>,
    ) {
        let storage = D::create_storage().await;
        status_test_helper(|opt| D::options(&storage, opt)).await
    }

    #[rstest_reuse::apply(testable_sequencer_data_source)]
    pub(crate) async fn state_signature_test_with_query_module<D: TestableSequencerDataSource>(
        _d: PhantomData<D>,
    ) {
        let storage = D::create_storage().await;
        state_signature_test_helper(|opt| D::options(&storage, opt)).await
    }

    #[rstest_reuse::apply(testable_sequencer_data_source)]
    pub(crate) async fn test_namespace_query<D: TestableSequencerDataSource>(_d: PhantomData<D>) {
        // Arbitrary transaction, arbitrary namespace ID
        let ns_id = NamespaceId::from(42_u32);
        let txn = Transaction::new(ns_id, vec![1, 2, 3, 4]);

        // Start query service.
        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let storage = D::create_storage().await;
        let network_config = TestConfigBuilder::default().build();
        let config = TestNetworkConfigBuilder::default()
            .api_config(D::options(&storage, Options::with_port(port)).submit(Default::default()))
            .network_config(network_config)
            .build();
        let network = TestNetwork::new(config, TEST_UPGRADE).await;
        let mut events = network.server.event_stream();

        // Connect client.
        let client: Client<ClientErr, StaticVersion<0, 1>> =
            Client::new(format!("http://localhost:{port}").parse().unwrap());
        client.connect(None).await;

        let hash = client
            .post("submit/submit")
            .body_json(&txn)
            .unwrap()
            .send()
            .await
            .unwrap();
        assert_eq!(txn.commit(), hash);

        // Wait for a Decide event containing transaction matching the one we sent
        let block_height = wait_for_decide_on_handle(&mut events, &txn).await.0 as usize;
        tracing::info!(block_height, "transaction sequenced");

        // Submit a second transaction for range queries.
        let txn2 = Transaction::new(ns_id, vec![5, 6, 7, 8]);
        client
            .post::<Commitment<Transaction>>("submit/submit")
            .body_json(&txn2)
            .unwrap()
            .send()
            .await
            .unwrap();
        let block_height2 = wait_for_decide_on_handle(&mut events, &txn2).await.0 as usize;
        tracing::info!(block_height2, "transaction sequenced");

        // Wait for the query service to update to this block height.
        client
            .socket(&format!("availability/stream/blocks/{block_height2}"))
            .subscribe::<BlockQueryData<SeqTypes>>()
            .await
            .unwrap()
            .next()
            .await
            .unwrap()
            .unwrap();

        let mut found_txn = false;
        let mut found_empty_block = false;
        for block_num in 0..=block_height {
            let header: Header = client
                .get(&format!("availability/header/{block_num}"))
                .send()
                .await
                .unwrap();
            let ns_query_res: NamespaceProofQueryData = client
                .get(&format!("availability/block/{block_num}/namespace/{ns_id}"))
                .send()
                .await
                .unwrap();

            // Check other means of querying the same proof.
            assert_eq!(
                ns_query_res,
                client
                    .get(&format!(
                        "availability/block/hash/{}/namespace/{ns_id}",
                        header.commit()
                    ))
                    .send()
                    .await
                    .unwrap()
            );
            assert_eq!(
                ns_query_res,
                client
                    .get(&format!(
                        "availability/block/payload-hash/{}/namespace/{ns_id}",
                        header.payload_commitment()
                    ))
                    .send()
                    .await
                    .unwrap()
            );

            // Verify namespace proof if present
            if let Some(ns_proof) = ns_query_res.proof {
                let vid_common: VidCommonQueryData<SeqTypes> = client
                    .get(&format!("availability/vid/common/{block_num}"))
                    .send()
                    .await
                    .unwrap();
                ns_proof
                    .verify(
                        header.ns_table(),
                        &header.payload_commitment(),
                        vid_common.common(),
                    )
                    .unwrap();
            } else {
                // Namespace proof should be present if ns_id exists in ns_table
                assert!(header.ns_table().find_ns_id(&ns_id).is_none());
                assert!(ns_query_res.transactions.is_empty());
            }

            found_empty_block = found_empty_block || ns_query_res.transactions.is_empty();

            for txn in ns_query_res.transactions {
                if txn.commit() == hash {
                    // Ensure that we validate an inclusion proof
                    found_txn = true;
                }
            }
        }
        assert!(found_txn);
        assert!(found_empty_block);

        // Test range query.
        let ns_proofs: Vec<NamespaceProofQueryData> = client
            .get(&format!(
                "availability/block/{block_height}/{}/namespace/{ns_id}",
                block_height2 + 1
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(ns_proofs.len(), block_height2 + 1 - block_height);
        assert_eq!(&ns_proofs[0].transactions, std::slice::from_ref(&txn));
        assert_eq!(
            &ns_proofs[ns_proofs.len() - 1].transactions,
            std::slice::from_ref(&txn2)
        );
        for proof in &ns_proofs[1..ns_proofs.len() - 1] {
            assert_eq!(proof.transactions, &[]);
        }
    }

    #[rstest_reuse::apply(testable_sequencer_data_source)]
    pub(crate) async fn catchup_test_with_query_module<D: TestableSequencerDataSource>(
        _d: PhantomData<D>,
    ) {
        let storage = D::create_storage().await;
        catchup_test_helper(|opt| D::options(&storage, opt)).await
    }

    #[rstest_reuse::apply(testable_sequencer_data_source)]
    pub async fn test_non_consecutive_decide_with_failing_event_consumer<D>(_d: PhantomData<D>)
    where
        D: TestableSequencerDataSource + Debug + 'static,
    {
        use hotshot_types::new_protocol::CoordinatorEvent;

        #[derive(Clone, Copy, Debug)]
        struct FailConsumer;

        #[async_trait]
        impl EventConsumer for FailConsumer {
            async fn handle_event(&self, _: &CoordinatorEvent<SeqTypes>) -> anyhow::Result<()> {
                bail!("mock error injection");
            }
        }

        let (pubkey, privkey) = PubKey::generated_from_seed_indexed([0; 32], 1);

        let storage = D::create_storage().await;
        let persistence = D::persistence_options(&storage).create().await.unwrap();
        let data_source: Arc<StorageState<_>> = Arc::new(StorageState::new(
            D::create(D::persistence_options(&storage), Default::default(), false)
                .await
                .unwrap(),
            ApiState::new(future::pending()),
        ));

        // Create two non-consecutive leaf chains.
        let mut chain1 = vec![];

        let node_state = NodeState::mock().with_genesis_version(NEW_PROTOCOL_VERSION);
        let genesis = Leaf2::genesis(&Default::default(), &node_state, TEST_UPGRADE.base).await;
        let payload = genesis.block_payload().unwrap();
        let payload_bytes_arc = payload.encode();

        let avidm_param = init_avidm_gf2_param(2).unwrap();
        let weights = vec![1u32; 2];

        let ns_table = parse_ns_table(payload.byte_len().as_usize(), &payload.ns_table().encode());
        let (payload_commitment, common, shares) =
            AvidmGf2Scheme::ns_disperse(&avidm_param, &weights, &payload_bytes_arc, ns_table)
                .unwrap();

        let mut quorum_proposal = QuorumProposalWrapper::<SeqTypes> {
            proposal: QuorumProposal2::<SeqTypes> {
                block_header: genesis.block_header().clone(),
                view_number: ViewNumber::genesis(),
                justify_qc: QuorumCertificate2::genesis(
                    &ValidatedState::default(),
                    &node_state,
                    TEST_UPGRADE,
                )
                .await,
                upgrade_certificate: None,
                view_change_evidence: None,
                next_drb_result: None,
                next_epoch_justify_qc: None,
                epoch: None,
                state_cert: None,
            },
        };
        let mut qc =
            QuorumCertificate2::genesis(&ValidatedState::default(), &node_state, TEST_UPGRADE)
                .await;

        // Long enough that the gap at view 2 falls outside `DECIDE_GAP_FILL_HORIZON` of the newest
        // decide, so the leaves after it are delivered rather than held for a gap-fill decide.
        let chain_len = 3 + DECIDE_GAP_FILL_HORIZON;
        let mut justify_qc = qc.clone();
        for i in 0..chain_len {
            *quorum_proposal.proposal.block_header.height_mut() = i;
            quorum_proposal.proposal.view_number = ViewNumber::new(i);
            quorum_proposal.proposal.justify_qc = justify_qc;
            let leaf = Leaf2::from_quorum_proposal(&quorum_proposal);
            qc.view_number = leaf.view_number();
            qc.data.leaf_commit = Committable::commit(&leaf);
            justify_qc = qc.clone();
            chain1.push((leaf.clone(), CertificatePair::non_epoch_change(qc.clone())));

            // Include a quorum proposal for each leaf.
            let quorum_proposal_signature = PubKey::sign(
                &privkey,
                &bincode::serialize(&quorum_proposal).unwrap(),
                SchemeId::Bls,
            )
            .expect("Failed to sign quorum_proposal");
            persistence
                .append_quorum_proposal2(&Proposal {
                    data: quorum_proposal.clone(),
                    signature: quorum_proposal_signature,
                    _pd: Default::default(),
                })
                .await
                .unwrap();

            // Include VID information for each leaf.
            let share: VidDisperseShare<SeqTypes> = AvidmGf2DisperseShare {
                view_number: leaf.view_number(),
                payload_commitment,
                share: shares[0].clone(),
                recipient_key: pubkey,
                epoch: Some(EpochNumber::new(0)),
                target_epoch: Some(EpochNumber::new(0)),
                common: common.clone(),
            }
            .into();

            persistence
                .append_vid(&bls_signed_vid_share(share, &privkey))
                .await
                .unwrap();

            // Include payload information for each leaf.
            let block_payload_signature = PubKey::sign(&privkey, &payload_bytes_arc, SchemeId::Bls)
                .expect("Failed to sign block payload");
            let da_proposal_inner = DaProposal2::<SeqTypes> {
                encoded_transactions: payload_bytes_arc.clone(),
                metadata: payload.ns_table().clone(),
                view_number: leaf.view_number(),
                epoch: Some(EpochNumber::new(0)),
                epoch_transition_indicator: EpochTransitionIndicator::NotInTransition,
            };
            let da_proposal = Proposal {
                data: da_proposal_inner,
                signature: block_payload_signature,
                _pd: Default::default(),
            };
            persistence
                .append_da2(&da_proposal, VidCommitment::V2(payload_commitment))
                .await
                .unwrap();
        }
        // Split into two chains.
        let mut chain2 = chain1.split_off(2);
        // Make non-consecutive (i.e. we skip a leaf).
        chain2.remove(0);

        // Decide 2 leaves, but fail in event processing.
        let leaf_chain = chain1
            .iter()
            .map(|(leaf, qc)| (leaf_info(leaf.clone()), qc.clone()))
            .collect::<Vec<_>>();
        tracing::info!("decide with event handling failure");
        persistence
            .append_decided_leaves(
                ViewNumber::new(1),
                leaf_chain.iter().map(|(leaf, qc)| (leaf, qc.clone())),
                &FailConsumer,
            )
            .await
            .unwrap();

        // Now decide remaining leaves successfully. We should now process a decide event for all
        // the leaves.
        let consumer = ApiEventConsumer::from(data_source.clone());
        let leaf_chain = chain2
            .iter()
            .map(|(leaf, qc)| (leaf_info(leaf.clone()), qc.clone()))
            .collect::<Vec<_>>();
        tracing::info!("decide successfully");
        persistence
            .append_decided_leaves(
                ViewNumber::new(chain_len - 1),
                leaf_chain.iter().map(|(leaf, qc)| (leaf, qc.clone())),
                &consumer,
            )
            .await
            .unwrap();

        // Check that the leaves were moved to archive storage, along with payload and VID
        // information.
        for (leaf, cert) in chain1.iter().chain(&chain2) {
            tracing::info!(height = leaf.height(), "check archive");
            let qd = data_source.get_leaf(leaf.height() as usize).await.await;
            let stored_leaf: Leaf2 = qd.leaf().clone();
            let stored_qc = qd.qc().clone();
            assert_eq!(&stored_leaf, leaf);
            assert_eq!(&stored_qc, cert.qc());

            data_source
                .get_block(leaf.height() as usize)
                .await
                .try_resolve()
                .ok()
                .unwrap();
            data_source
                .get_vid_common(leaf.height() as usize)
                .await
                .try_resolve()
                .ok()
                .unwrap();

            // Check that all data has been garbage collected for the decided views.
            assert!(
                persistence
                    .load_da_proposal(leaf.view_number())
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                persistence
                    .load_vid_share(leaf.view_number())
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                persistence
                    .load_quorum_proposal(leaf.view_number())
                    .await
                    .is_err()
            );
        }

        // Check that data has _not_ been garbage collected for the missing view.
        assert!(
            persistence
                .load_da_proposal(ViewNumber::new(2))
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            persistence
                .load_vid_share(ViewNumber::new(2))
                .await
                .unwrap()
                .is_some()
        );
        persistence
            .load_quorum_proposal(ViewNumber::new(2))
            .await
            .unwrap();
    }

    #[rstest_reuse::apply(testable_sequencer_data_source)]
    pub async fn test_decide_missing_data<D>(_d: PhantomData<D>)
    where
        D: TestableSequencerDataSource + Debug + 'static,
    {
        use ark_serialize::CanonicalDeserialize;

        let storage = D::create_storage().await;
        let persistence = D::persistence_options(&storage).create().await.unwrap();
        let data_source: Arc<StorageState<_>> = Arc::new(StorageState::new(
            D::create(D::persistence_options(&storage), Default::default(), false)
                .await
                .unwrap(),
            ApiState::new(future::pending()),
        ));
        let consumer = ApiEventConsumer::from(data_source.clone());

        let node_state = NodeState::mock().with_genesis_version(NEW_PROTOCOL_VERSION);
        let mut qc =
            QuorumCertificate2::genesis(&ValidatedState::default(), &node_state, TEST_UPGRADE)
                .await;
        let leaf = Leaf2::genesis(&ValidatedState::default(), &node_state, TEST_UPGRADE.base).await;

        // Append the genesis leaf. We don't use this for the test, because the update function will
        // automatically fill in the missing data for genesis. We just append this to get into a
        // consistent state to then append the leaf from view 1, which will have missing data.
        tracing::info!(?leaf, ?qc, "decide genesis leaf");
        persistence
            .append_decided_leaves(
                leaf.view_number(),
                [(
                    &leaf_info(leaf.clone()),
                    CertificatePair::non_epoch_change(qc.clone()),
                )],
                &consumer,
            )
            .await
            .unwrap();

        // Create another leaf, with missing data. We have to use a different payload commitment,
        // otherwise the database will be able to combine the empty payload from the genesis block
        // with this header, and the payload will not actually be missing.
        let mut block_header = leaf.block_header().clone();
        *block_header.height_mut() += 1;
        *block_header.payload_commitment_mut() = VidCommitment::V2(
            CanonicalDeserialize::deserialize_uncompressed_unchecked([1u8; 32].as_slice()).unwrap(),
        );
        let qp = QuorumProposalWrapper {
            proposal: QuorumProposal2 {
                block_header,
                view_number: leaf.view_number() + 1,
                justify_qc: qc.clone(),
                upgrade_certificate: None,
                view_change_evidence: None,
                next_drb_result: None,
                next_epoch_justify_qc: None,
                epoch: None,
                state_cert: None,
            },
        };

        let leaf = Leaf2::from_quorum_proposal(&qp);
        qc.view_number = leaf.view_number();
        qc.data.leaf_commit = Committable::commit(&leaf);

        // Decide a leaf without the corresponding payload or VID.
        tracing::info!(?leaf, ?qc, "append leaf 1");
        persistence
            .append_decided_leaves(
                leaf.view_number(),
                [(
                    &leaf_info(leaf.clone()),
                    CertificatePair::non_epoch_change(qc),
                )],
                &consumer,
            )
            .await
            .unwrap();

        // Check that we still processed the leaf.
        assert_eq!(leaf, data_source.get_leaf(1).await.await.leaf().clone());
        assert!(data_source.get_vid_common(1).await.is_pending());
        assert!(data_source.get_block(1).await.is_pending());
    }

    fn leaf_info(leaf: Leaf2) -> LeafInfo<SeqTypes> {
        LeafInfo {
            leaf,
            vid_share: None,
            state: Default::default(),
            delta: None,
            state_cert: None,
        }
    }
}

#[cfg(test)]
mod test {
    use std::{
        collections::{BTreeSet, HashMap, HashSet},
        marker::PhantomData,
        time::{Duration, Instant},
    };

    use ::light_client::{
        consensus::{
            header::HeaderProof,
            leaf::{LeafProof, LeafProofHint},
            namespace::NamespaceProof,
            payload::PayloadProof,
        },
        testing::EpochChangeQuorum,
    };
    use alloy::{
        eips::BlockId,
        network::EthereumWallet,
        primitives::{Address, U256},
        providers::{ProviderBuilder, ext::AnvilApi},
    };
    use async_lock::Mutex;
    use committable::{Commitment, Committable};
    use espresso_api::v1::node::StakeTablePeer;
    use espresso_contract_deployer::{
        Contract, Contracts, builder::DeployerArgsBuilder,
        network_config::light_client_genesis_from_stake_table,
    };
    use espresso_types::{
        BackoffParams, FeeAmount, Header, L1ClientOptions, LcContractFinalizedState, NamespaceId,
        NamespaceProofQueryData, NsProof, RegisteredValidatorMap, RewardDistributor,
        StakeTableState, StateCertQueryDataV1, StateCertQueryDataV2, TEST_UPGRADE, ValidatedState,
        ValidatorLeaderCounts,
        config::PublicHotShotConfig,
        traits::{NullEventConsumer, PersistenceOptions},
        v0_3::{AuthenticatedValidator, COMMISSION_BASIS_POINTS, Fetcher, RewardAmount},
        v0_4::{RewardAccountV2, RewardMerkleProofV2},
        validators_from_l1_events,
    };
    use futures::{
        future::{self, join_all, try_join_all},
        stream::{StreamExt, TryStreamExt},
        try_join,
    };
    use hotshot_contract_adapter::{
        reward::{RewardAuthData, RewardClaimInput, RewardProofSiblings},
        sol_types::{EspToken, StakeTableV3},
        stake_table::StakeTableContractVersion,
    };
    use hotshot_metrics::{NoMetrics, prometheus::PrometheusMetrics};
    use hotshot_query_service::{
        availability::{
            BlockQueryData, BlockSummaryQueryData, LeafQueryData, TransactionQueryData,
            VidCommonQueryData,
        },
        data_source::{
            Transaction as _, VersionedDataSource,
            storage::{StorageConnectionType, UpdateAvailabilityStorage},
        },
        explorer::TransactionSummariesResponse,
        node::{SyncStatus, SyncStatusQueryData},
        types::HeightIndexed,
    };
    use hotshot_types::{
        ValidatorConfig,
        addr::NetAddr,
        consensus_signature::ConsensusPrivKey,
        data::EpochNumber,
        epoch_membership::EpochMembershipCoordinator,
        event::LeafInfo,
        new_protocol::CoordinatorEvent,
        simple_certificate::UpgradeCertificate,
        simple_vote::UpgradeProposalData,
        slh_dsa::SlhDsaPrivKey,
        traits::{block_contents::BlockHeader, election::Membership},
        utils::epoch_from_block_number,
        x25519,
    };
    use http_client::{
        Client, StatusCode,
        error::ClientErr,
        healthcheck::{AppHealth, HealthStatus},
    };
    use jf_merkle_tree_compat::{
        MerkleTreeScheme,
        prelude::{MerkleProof, Sha3Node},
    };
    use pretty_assertions::assert_matches;
    use rand::seq::SliceRandom;
    use rstest::rstest;
    use rstest_reuse::apply;
    use staking_cli::{
        Transaction as StakingTransaction, demo::DelegationConfig, fetch_commission,
        update_commission, update_network_config,
    };
    use test_helpers::{
        TestNetwork, TestNetworkConfigBuilder, catchup_test_helper, node_storage,
        state_signature_test_helper, status_test_helper, submit_test_helper, wait_for_committee,
    };
    use test_utils::reserve_tcp_port;
    use tokio::{
        net::{TcpListener, TcpStream},
        time::sleep,
    };
    use vbs::version::StaticVersion;
    use versions::{
        DRB_AND_HEADER_UPGRADE_VERSION, EPOCH_REWARD_VERSION, EPOCH_VERSION, LARGE_BLOCK_VERSION,
        MAX_SUPPORTED_VERSION, NEW_PROTOCOL_VERSION, Upgrade,
    };

    use self::data_source::{
        DataSourceOptions,
        testing::{DeferredMigration, TestableSequencerDataSource, TestableSqlDataSource},
    };
    use super::*;

    type Postgres = sql::postgres::DataSource;
    type Sqlite = sql::sqlite::DataSource;

    #[rstest_reuse::template]
    #[rstest::rstest]
    #[case::postgres(std::marker::PhantomData::<crate::api::sql::postgres::DataSource>)]
    #[case::sqlite(std::marker::PhantomData::<crate::api::sql::sqlite::DataSource>)]
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    pub(crate) fn sql_data_sources<D: TestableSqlDataSource>(
        #[case] _d: std::marker::PhantomData<D>,
    ) {
    }

    async fn wait_until_block_height(
        client: &Client<ClientErr, StaticVersion<0, 1>>,
        endpoint: &str,
        height: u64,
    ) {
        for _retry in 0.. {
            let bh = client
                .get::<u64>(endpoint)
                .send()
                .await
                .expect("block height not found");

            if bh >= height {
                return;
            }
            sleep(Duration::from_secs(3)).await;
        }
    }
    use espresso_types::{Certificate2, GenesisHeader};

    use crate::{
        CatchupParams, L1Params,
        api::{options::Query, test_helpers::STAKE_TABLE_CAPACITY_FOR_TEST},
        catchup::{NullStateCatchup, StatePeers},
        follower::{FollowerContext, FollowerOptions, FollowerParams, init_follower_node},
        genesis::{Genesis as NodeGenesis, L1Finalized, StakeTableConfig},
        legacy_chain::LegacyChain,
        persistence,
        persistence::no_storage,
        state::EmptyStateStart,
        testing::{
            TestConfig, TestConfigBuilder, decided_leaves, wait_for_decide_on_handle,
            wait_for_epochs,
        },
    };

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_healthcheck() {
        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let url = format!("http://localhost:{port}").parse().unwrap();
        let client: Client<ClientErr, StaticVersion<0, 1>> = Client::new(url);
        let options = Options::with_port(port);
        let network_config = TestConfigBuilder::default().build();
        let config = TestNetworkConfigBuilder::<5, _, NullStateCatchup>::default()
            .api_config(options)
            .network_config(network_config)
            .build();
        let _network = TestNetwork::new(config, TEST_UPGRADE).await;

        client.connect(None).await;
        let health = client.get::<AppHealth>("healthcheck").send().await.unwrap();
        assert_eq!(health.status, HealthStatus::Available);
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn status_test_without_query_module() {
        status_test_helper(|opt| opt).await
    }

    /// A node with an SLH-DSA secret names its SLH-DSA key in `status/keys`, and its BLS key as
    /// its consensus key, as before.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn status_keys_name_the_loaded_slh_dsa_key() {
        let secret = SlhDsaPrivKey::from_seed(&[9; 48]).unwrap();
        let slh_dsa_key = secret.public_key();
        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let mut network_config = TestConfigBuilder::default().build();
        let node = network_config.staking_priv_keys().remove(0);
        let bls_key = PubKey::from(node.bls.ver_key());
        network_config.set_consensus_keys(
            0,
            ConsensusPrivKey::new(node.bls.sign_key_ref().clone(), Some(secret)),
            node.state,
        );
        let storage = Sqlite::create_storage().await;
        let config = TestNetworkConfigBuilder::default()
            .api_config(Sqlite::options(&storage, Options::with_port(port)))
            .network_config(network_config)
            .build();
        let _network = TestNetwork::new(config, TEST_UPGRADE).await;
        let client: Client<ClientErr, StaticVersion<0, 1>> =
            Client::new(format!("http://localhost:{port}").parse().unwrap());
        client.connect(None).await;

        let v1: NodePublicKeys = client.get("status/keys").send().await.unwrap();
        let v2: serde_json::Value = client.get("v2/status/keys").send().await.unwrap();

        assert_eq!(v1.slh_dsa_key, Some(slh_dsa_key));
        assert_eq!(v1.consensus_key, bls_key);
        assert_eq!(v2["slhDsaKey"]["key"], slh_dsa_key.to_string());
        assert_eq!(v2["consensusKey"]["key"], bls_key.to_string());
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn submit_test_without_query_module() {
        submit_test_helper(|opt| opt).await
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn state_signature_test_without_query_module() {
        state_signature_test_helper(|opt| opt).await
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn catchup_test_without_query_module() {
        catchup_test_helper(|opt| opt).await
    }

    #[apply(sql_data_sources)]
    async fn test_leaf_only_data_source<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");

        let storage = D::create_storage().await;
        let options = D::leaf_only_ds_options(&storage, Options::with_port(port)).unwrap();

        let network_config = TestConfigBuilder::default().build();
        let config = TestNetworkConfigBuilder::default()
            .api_config(options)
            .network_config(network_config)
            .build();
        let _network = TestNetwork::new(config, TEST_UPGRADE).await;
        let url = format!("http://localhost:{port}").parse().unwrap();
        let client: Client<ClientErr, SequencerApiVersion> = Client::new(url);

        tracing::info!("waiting for blocks");
        client.connect(Some(Duration::from_secs(15))).await;
        // Wait until some blocks have been decided.

        let account = TestConfig::<5>::builder_key().fee_account();

        let _headers = client
            .socket("availability/stream/headers/0")
            .subscribe::<Header>()
            .await
            .unwrap()
            .take(10)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();

        for i in 1..5 {
            let leaf = client
                .get::<LeafQueryData<SeqTypes>>(&format!("availability/leaf/{i}"))
                .send()
                .await
                .unwrap();

            assert_eq!(leaf.height(), i);

            let header = client
                .get::<Header>(&format!("availability/header/{i}"))
                .send()
                .await
                .unwrap();

            assert_eq!(header.height(), i);

            let vid = client
                .get::<VidCommonQueryData<SeqTypes>>(&format!("availability/vid/common/{i}"))
                .send()
                .await
                .unwrap();

            assert_eq!(vid.height(), i);

            client
                .get::<MerkleProof<Commitment<Header>, u64, Sha3Node, 3>>(&format!(
                    "block-state/{i}/{}",
                    i - 1
                ))
                .send()
                .await
                .unwrap();

            client
                .get::<MerkleProof<FeeAmount, FeeAccount, Sha3Node, 256>>(&format!(
                    "fee-state/{}/{}",
                    i + 1,
                    account
                ))
                .send()
                .await
                .unwrap();
        }

        // This would fail even though we have processed atleast 10 leaves
        // this is because light weight nodes only support leaves, headers and VID
        client
            .get::<BlockQueryData<SeqTypes>>("availability/block/1")
            .send()
            .await
            .unwrap_err();
    }

    #[apply(sql_data_sources)]
    async fn test_database_metadata_endpoints<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");

        let storage = D::create_storage().await;
        let options = D::options(&storage, Options::with_port(port));

        let network_config = TestConfigBuilder::default().build();
        let config = TestNetworkConfigBuilder::default()
            .api_config(options)
            .network_config(network_config)
            .build();
        let _network = TestNetwork::new(config, TEST_UPGRADE).await;
        let url = format!("http://localhost:{port}").parse().unwrap();
        let client: Client<ClientErr, SequencerApiVersion> = Client::new(url);
        client.connect(Some(Duration::from_secs(15))).await;

        let table_sizes = client
            .get::<Vec<TableSize>>("database/table-sizes")
            .send()
            .await
            .unwrap();
        assert!(!table_sizes.is_empty());

        // Deferred backfill migrations register tracking rows at node startup, so the list may
        // be non-empty; just check the entries are well-formed.
        let migration_status = client
            .get::<Vec<MigrationStatus>>("database/migration-status")
            .send()
            .await
            .unwrap();
        assert!(migration_status.iter().all(|m| !m.name.is_empty()));
    }

    /// A namespace proof range ahead of the chain tip gives up like the other range endpoints,
    /// instead of holding one of the server's request slots until the chain gets there.
    #[apply(sql_data_sources)]
    async fn test_namespace_proof_range_ahead_of_tip_is_not_found<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) {
        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let storage = D::create_storage().await;
        let options = D::options(&storage, Options::with_port(port));
        let config = TestNetworkConfigBuilder::default()
            .api_config(options)
            .network_config(TestConfigBuilder::default().build())
            .build();
        let _network = TestNetwork::new(config, TEST_UPGRADE).await;
        let url = format!("http://localhost:{port}").parse().unwrap();
        let client: Client<ClientErr, SequencerApiVersion> = Client::new(url);
        client.connect(Some(Duration::from_secs(15))).await;

        for route in [
            "availability/block/1000000/1000005/namespace/0",
            "v2/availability/namespace-proof-range?from=1000000&until=1000005&namespace=0",
        ] {
            let err = tokio::time::timeout(
                Duration::from_secs(10),
                client.get::<serde_json::Value>(route).send(),
            )
            .await
            .unwrap_or_else(|_| panic!("{route} did not answer"))
            .expect_err(route);
            assert_eq!(err.status, StatusCode::NOT_FOUND, "{route}");
        }
    }

    /// A pruned node keeps no totals from genesis, so every route that serves them is a 404 on v1
    /// and v2, even for a range of blocks the node stores.
    #[apply(sql_data_sources)]
    async fn test_pruned_node_totals_are_not_found<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let storage = D::create_storage().await;
        let mut db_opt = D::tmp_options(&storage);
        db_opt.prune = true;
        let config = TestNetworkConfigBuilder::default()
            .api_config(Options::with_port(port).query_sql(Query::default(), db_opt))
            .network_config(TestConfigBuilder::default().build())
            .build();
        let _network = TestNetwork::new(config, TEST_UPGRADE).await;
        let client: Client<ClientErr, StaticVersion<0, 1>> =
            Client::new(format!("http://localhost:{port}").parse().unwrap());
        assert!(client.connect(Some(Duration::from_secs(60))).await);
        tokio::time::timeout(
            Duration::from_secs(120),
            wait_until_block_height(&client, "status/block-height", 2),
        )
        .await
        .expect("network did not reach block height 2");

        for route in [
            "node/transactions/count",
            "node/transactions/count/0/1",
            "node/transactions/count/namespace/0",
            "node/payloads/size",
            "node/payloads/size/0/1",
            "node/payloads/size/namespace/0",
            "explorer/explorer-summary",
            "v2/node/transaction-count",
            "v2/node/transaction-count?from=0&to=1",
            "v2/node/transaction-count?namespace=0",
            "v2/node/payload-size",
            "v2/node/payload-size?from=0&to=1",
            "v2/node/payload-size?namespace=0",
            "v2/explorer/summary",
        ] {
            let err = client
                .get::<serde_json::Value>(route)
                .send()
                .await
                .expect_err(route);
            assert_eq!(err.status, StatusCode::NOT_FOUND, "{route}");
        }
    }

    /// Typed light client errors reach the HTTP client with their own status, not as a 500.
    #[apply(sql_data_sources)]
    async fn test_light_client_proof_errors_keep_their_status<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) {
        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let storage = D::create_storage().await;
        let config = TestNetworkConfigBuilder::default()
            .api_config(D::options(&storage, Options::with_port(port)))
            .network_config(TestConfigBuilder::default().build())
            .build();
        let _network = TestNetwork::new(config, TEST_UPGRADE).await;

        let client: Client<ClientErr, StaticVersion<0, 1>> =
            Client::new(format!("http://localhost:{port}").parse().unwrap());
        assert!(client.connect(Some(Duration::from_secs(60))).await);
        tokio::time::timeout(
            Duration::from_secs(120),
            wait_until_block_height(&client, "status/block-height", 2),
        )
        .await
        .expect("network did not reach block height 2");

        let past_limit =
            hotshot_query_service::availability::Options::default().large_object_range_limit + 1;
        for (path, status) in [
            // A finalized height must be past the requested leaf.
            ("leaf/1/1".to_string(), reqwest::StatusCode::BAD_REQUEST),
            // A header proof's root must be past the requested header.
            ("header/1/1".to_string(), reqwest::StatusCode::BAD_REQUEST),
            // This 404 comes from the header proof helper, exercising `lc_error`.
            (
                "header/1000001/1000000".to_string(),
                reqwest::StatusCode::NOT_FOUND,
            ),
            (
                format!("payload/0/{past_limit}"),
                reqwest::StatusCode::BAD_REQUEST,
            ),
        ] {
            let res = reqwest::get(format!("http://localhost:{port}/v1/light-client/{path}"))
                .await
                .unwrap();
            assert_eq!(res.status(), status, "{path}");
        }
    }

    async fn run_catchup_test<D: TestableSqlDataSource>(url_suffix: &str) {
        // Start a sequencer network, using the query service for catchup. Node 0 keeps merklized
        // state in SQL: in memory it holds only the states from its decided view up, and a node
        // restarted under load handles proposals behind the network, so by the time it asks for
        // a parent's frontier a peer without storage has dropped that view, and the request
        // retries forever.
        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        const NUM_NODES: usize = 5;
        let storage = D::create_storage().await;

        let url: url::Url = format!("http://localhost:{port}{url_suffix}")
            .parse()
            .unwrap();

        let config = TestNetworkConfigBuilder::<NUM_NODES, _, _>::with_num_nodes()
            .api_config(D::options(&storage, Options::with_port(port)))
            .network_config(TestConfigBuilder::default().build())
            .without_api_catchup()
            .catchups(std::array::from_fn(|_| {
                StatePeers::<StaticVersion<0, 1>>::from_urls(
                    vec![url.clone()],
                    Default::default(),
                    Duration::from_secs(2),
                    &NoMetrics,
                )
            }))
            .build();
        let mut network = TestNetwork::new(config, TEST_UPGRADE).await;
        let catchup = StatePeers::<StaticVersion<0, 1>>::from_urls(
            vec![url],
            Default::default(),
            Duration::from_secs(2),
            &NoMetrics,
        );
        restarted_node_catches_up(&mut network, catchup).await;
    }

    /// Restarts replica 1 from genesis after the network has moved on without it, and waits for
    /// it to decide blocks past the height the network had reached when it came back, with a
    /// state it validated itself. We don't just stop consensus and restart it; we fully drop the
    /// node and recreate it so it loses all of its temporary state. It should be able to catch up
    /// by listening to proposals and then rebuild its state with `catchup`.
    async fn restarted_node_catches_up<const NUM_NODES: usize>(
        network: &mut TestNetwork<no_storage::Options, NUM_NODES>,
        catchup: impl StateCatchup + 'static,
    ) {
        // A decide proves only that the node hears the network: it takes a proposal and its two
        // certificates, all broadcast, and never a validated state. A state this node computed
        // carries a delta, where the `from_header` stub it holds otherwise has none.
        restart_from_genesis_and_decide(network, catchup, |info| info.delta.is_some()).await;
    }

    /// Restarts replica 1 from genesis after the network has moved on without it, then waits for
    /// it to decide a leaf past the height the network had reached when it came back that also
    /// satisfies `caught_up`. Returns every leaf it decided on the way, oldest first.
    async fn restart_from_genesis_and_decide<const NUM_NODES: usize>(
        network: &mut TestNetwork<no_storage::Options, NUM_NODES>,
        catchup: impl StateCatchup + 'static,
        caught_up: impl Fn(&LeafInfo<SeqTypes>) -> bool,
    ) -> Vec<LeafInfo<SeqTypes>> {
        // Wait for replica 1 to reach a (non-genesis) decide, before disconnecting it.
        let mut events = network.node(1).event_stream();
        loop {
            let event = events.next().await.unwrap();
            let Some(leaf_chain) = decided_leaves(&event) else {
                continue;
            };
            if leaf_chain[0].leaf.height() > 0 {
                break;
            }
        }

        tracing::info!("shutting down node");
        network.stop_node(1).await;

        // Wait for a few blocks to pass while the node is down, so it falls behind.
        network
            .server
            .event_stream()
            .filter(|event| future::ready(decided_leaves(event).is_some()))
            .take(3)
            .collect::<Vec<_>>()
            .await;

        tracing::info!("restarting node");
        let target = network.server.decided_leaf().await.height() + 3;
        let node = network
            .start_stopped_node(
                1,
                network.genesis_state(1),
                no_storage::Options,
                catchup,
                TEST_UPGRADE,
            )
            .await;
        let mut events = node.event_stream();
        let mut decided = Vec::new();
        let done = timeout(Duration::from_secs(120), async {
            loop {
                let event = events.next().await.unwrap();
                let Some(chain) = decided_leaves(&event) else {
                    continue;
                };
                decided.extend(chain.iter().rev().cloned());
                let newest = &chain[0];
                if newest.leaf.height() >= target && caught_up(newest) {
                    break;
                }
            }
        })
        .await;
        assert!(
            done.is_ok(),
            "restarted node never caught up to height {target}; decided (height, validated): {:?}",
            decided
                .iter()
                .map(|info| (info.leaf.height(), info.delta.is_some()))
                .collect::<Vec<_>>()
        );
        decided
    }

    #[apply(sql_data_sources)]
    async fn test_catchup<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        run_catchup_test::<D>("").await;
    }

    #[apply(sql_data_sources)]
    async fn test_catchup_v0<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        run_catchup_test::<D>("/v0").await;
    }

    #[apply(sql_data_sources)]
    async fn test_catchup_v1<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        run_catchup_test::<D>("/v1").await;
    }

    /// Without HTTP state peers, a node restarted from genesis seeds a stub for its first decided
    /// leaf and catches up over request-response at that decided view, which peers still hold.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_restart_no_state_peers_catches_up_over_request_response() {
        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        const NUM_NODES: usize = 5;
        let config = TestNetworkConfigBuilder::<NUM_NODES, _, _>::with_num_nodes()
            .api_config(Options::with_port(port))
            .network_config(TestConfigBuilder::default().build())
            .without_api_catchup()
            .build();
        let mut network = TestNetwork::new(config, TEST_UPGRADE).await;
        restart_from_genesis_and_decide(&mut network, NullStateCatchup::default(), |info| {
            info.delta.is_some()
        })
        .await;
    }

    /// A five-node network with node 0's SQL API on `port`, and the databases that stop with it.
    struct SqlNetwork<D: TestableSqlDataSource> {
        network: TestNetwork<D::Options, 5>,
        port: u16,
        client: Client<ClientErr, SequencerApiVersion>,
        _dbs: Vec<<D as TestableSequencerDataSource>::Storage>,
    }

    impl<D: TestableSqlDataSource> SqlNetwork<D> {
        /// Starts the network and waits until it has decided past block `root + 1`.
        async fn decided_past(root: u64) -> Self {
            let port = reserve_tcp_port().expect("OS should have ephemeral ports available");
            let dbs = join_all((0..5).map(|_| D::create_storage())).await;
            let persistence: [_; 5] = dbs
                .iter()
                .map(<D as TestableSequencerDataSource>::persistence_options)
                .collect::<Vec<_>>()
                .try_into()
                .unwrap();
            let config = TestNetworkConfigBuilder::<5, _, _>::with_num_nodes()
                .api_config(D::options(&dbs[0], Options::with_port(port)))
                .persistences(persistence)
                .network_config(TestConfigBuilder::default().build())
                .build();
            let network = TestNetwork::new(config, TEST_UPGRADE).await;

            let mut decided = network.server.event_stream().filter_map(|event| {
                future::ready(match event {
                    CoordinatorEvent::NewDecide { leaf_infos, .. } => {
                        Some(leaf_infos[0].leaf.clone())
                    },
                    _ => None,
                })
            });
            tokio::time::timeout(Duration::from_secs(120), async {
                loop {
                    let leaf = decided.next().await.unwrap();
                    if leaf.height() >= root + 2 {
                        return;
                    }
                }
            })
            .await
            .expect("network did not decide enough blocks");
            drop(decided);
            let client = Client::new(format!("http://localhost:{port}").parse().unwrap());
            Self {
                network,
                port,
                client,
                _dbs: dbs,
            }
        }

        /// The header at `height` from node 0's availability API.
        async fn header(&self, height: u64) -> Header {
            self.client
                .get(&format!("availability/header/{height}"))
                .send()
                .await
                .unwrap()
        }
    }

    /// The SQL node answers `Request::HeaderProof` over request-response with a proof that
    /// verifies against the block Merkle root of the requested snapshot.
    #[apply(sql_data_sources)]
    async fn test_header_proof_over_request_response<D>(_d: PhantomData<D>)
    where
        D: TestableSqlDataSource,
    {
        const ROOT: u64 = 5;
        const HEIGHT: u64 = 3;
        let sql = SqlNetwork::<D>::decided_past(ROOT).await;
        let root_header = sql.header(ROOT).await;

        let response = tokio::time::timeout(
            Duration::from_secs(60),
            sql.network.peers[0]
                .request_response_protocol
                .request_indefinitely(
                    Request::HeaderProof {
                        root: ROOT,
                        height: HEIGHT,
                    },
                    |_request, response| async move { Ok(response) },
                ),
        )
        .await
        .expect("no peer answered")
        .unwrap();
        let Response::HeaderProof(proof) = response else {
            panic!("expected a header proof, got {response:?}");
        };
        let header = proof
            .verify_at_height(root_header.block_merkle_tree_root(), HEIGHT)
            .unwrap();
        assert_eq!(header.height(), HEIGHT);
    }

    /// State peers answer the two LC contract seed requests over HTTP, move on from an
    /// unreachable first peer, and reject a root the contract does not commit to.
    #[apply(sql_data_sources)]
    async fn test_state_peers_serve_lc_contract_seed_requests<D>(_d: PhantomData<D>)
    where
        D: TestableSqlDataSource,
    {
        const ROOT: u64 = 5;
        const HEIGHT: u64 = 3;
        let sql = SqlNetwork::<D>::decided_past(ROOT).await;
        let root_header = sql.header(ROOT).await;
        let other_header = sql.header(HEIGHT).await;
        let lc_contract_state = |header: &Header| LcContractFinalizedState {
            height: ROOT,
            block_comm_root: header
                .get_light_client_state(ViewNumber::new(0))
                .unwrap()
                .block_comm_root,
        };

        let dead_port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let dead_url: Url = format!("http://127.0.0.1:{dead_port}").parse().unwrap();
        let metrics = PrometheusMetrics::default();
        let peers = StatePeers::<SequencerApiVersion>::from_urls(
            vec![
                dead_url.clone(),
                format!("http://localhost:{}", sql.port).parse().unwrap(),
            ],
            BackoffParams::default(),
            Duration::from_secs(5),
            &metrics,
        );

        let root = peers
            .try_fetch_lc_contract_block_merkle_root(0, &lc_contract_state(&root_header))
            .await
            .unwrap();
        assert_eq!(root, root_header.block_merkle_tree_root());
        let header = peers
            .try_fetch_proven_header(0, ROOT, root, HEIGHT)
            .await
            .unwrap();
        assert_eq!(header, other_header);
        let export = metrics.export().unwrap();
        let failures = format!("catchup_request_failures{{peer=\"{dead_url}\"}}");
        assert_eq!(
            metric_value(&export, &failures),
            Some(1.0),
            "the unreachable peer was not tried first:\n{export}"
        );

        peers
            .try_fetch_lc_contract_block_merkle_root(0, &lc_contract_state(&other_header))
            .await
            .unwrap_err();
        peers
            .try_fetch_proven_header(0, ROOT, other_header.block_merkle_tree_root(), HEIGHT)
            .await
            .unwrap_err();
    }

    /// A query node with a gap must fill it from a peer over the path production runs: the
    /// proactive scanner, `LightClientProvider`, the light-client HTTP client and the peer's
    /// endpoints. One node takes part in consensus while the chain is built, then is shut down and
    /// brought back with a query database holding every leaf and one empty payload, the state a
    /// node is in once its leaf scan is done: payload dedup reads every empty height as present,
    /// and the non-empty ones are the fragmented set mainnet leaves behind.
    ///
    /// What this pins is that the production wiring converges on the peer's data, not that the
    /// ranges endpoints carried it. Consensus is not restarted, but two other writers remain: the
    /// startup replay of decides persisted before the shutdown, and the aggregator's payload
    /// fetches by hash. Both are bounded and neither uses a ranges request, so they cost the test
    /// its claim on the route rather than its result;
    /// `test_scanner_backfills_over_ranges_endpoints_only` is what covers the route.
    #[apply(sql_data_sources)]
    async fn test_query_service_catchup_from_peer<D>(_d: PhantomData<D>)
    where
        D: TestableSqlDataSource,
        for<'a> <D as VersionedDataSource>::Transaction<'a>: UpdateAvailabilityStorage<SeqTypes>,
    {
        const NUM_NODES: usize = 5;
        const LATE: usize = NUM_NODES - 1;
        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let late_port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let peer_url: Url = format!("http://localhost:{port}").parse().unwrap();
        let state_peers = || {
            StatePeers::<SequencerApiVersion>::from_urls(
                vec![peer_url.clone()],
                Default::default(),
                Duration::from_secs(2),
                &NoMetrics,
            )
        };

        let dbs = join_all((0..NUM_NODES).map(|_| D::create_storage())).await;
        let persistence: [_; NUM_NODES] = dbs
            .iter()
            .map(<D as TestableSequencerDataSource>::persistence_options)
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        let config = TestNetworkConfigBuilder::<NUM_NODES, _, _>::with_num_nodes()
            .api_config(D::options(&dbs[0], Options::with_port(port)))
            .persistences(persistence)
            .catchups(std::array::from_fn(|_| state_peers()))
            .network_config(TestConfigBuilder::default().build())
            .build();
        let mut network = TestNetwork::new(config, TEST_UPGRADE).await;

        // Interleave transactions with idle views so the chain gets both non-empty and empty
        // blocks. Which heights land either way is up to the builder, so the shape is read back
        // from the peer below rather than assumed here.
        let namespace = NamespaceId::from(7_u32);
        let mut decided = network.server.event_stream().filter_map(|event| {
            future::ready(match event {
                CoordinatorEvent::NewDecide { leaf_infos, .. } => Some(leaf_infos[0].leaf.clone()),
                _ => None,
            })
        });
        let height = tokio::time::timeout(Duration::from_secs(180), async {
            let mut height = 0;
            for i in 0..4u8 {
                network
                    .server
                    .submit_transaction(Transaction::new(namespace, vec![i; 8]))
                    .await
                    .unwrap();
                // Wait for it to be sequenced, then let a couple more views decide.
                loop {
                    let leaf = decided.next().await.unwrap();
                    height = leaf.height();
                    if leaf
                        .block_header()
                        .ns_table()
                        .find_ns_id(&namespace)
                        .is_some()
                    {
                        break;
                    }
                }
                for _ in 0..2 {
                    height = decided.next().await.unwrap().height();
                }
            }
            // A finality proof for a leaf needs a QC two-chain above it, so leave the last
            // non-empty block well below the tip.
            for _ in 0..3 {
                height = decided.next().await.unwrap().height();
            }
            height
        })
        .await
        .expect("network did not sequence the test transactions");
        drop(decided);

        // Take the last node out of consensus; it comes back below as the late query node. As in
        // `restart_node`, its coordinator port is only free once the aborted tasks let go of it.
        network.peers[LATE - 1].shut_down().await;
        let addr = network.cfg.coordinator_addr(LATE).to_string();
        tokio::time::timeout(Duration::from_secs(60), async {
            while std::net::TcpListener::bind(&addr).is_err() {
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("shut-down node did not release its coordinator port");

        // Seed the late node with every leaf plus one empty block, the state a node reaches once
        // its leaf scan is done. Payload dedup then makes every empty height read as present. Not
        // the genesis block: its payload commitment is not the one the chain's empty blocks share.
        let peer: Client<ClientErr, SequencerApiVersion> = Client::new(peer_url.clone());
        let leaves: Vec<LeafQueryData<SeqTypes>> = peer
            .get(&format!("availability/leaf/0/{}", height + 1))
            .send()
            .await
            .unwrap();
        let blocks: Vec<BlockQueryData<SeqTypes>> = peer
            .get(&format!("availability/block/0/{}", height + 1))
            .send()
            .await
            .unwrap();
        let (empty, non_empty): (Vec<_>, Vec<_>) = blocks
            .iter()
            .filter(|block| block.height() > 0)
            .partition(|block| block.num_transactions() == 0);
        assert!(
            non_empty.len() >= 2 && !empty.is_empty(),
            "chain of {} heights is not a mix of empty and non-empty blocks",
            blocks.len()
        );
        {
            // No proactive fetching: this handle only seeds, and a scanner of its own would race
            // the late node for the same database.
            let mut opt = D::tmp_options(&dbs[LATE]);
            opt.disable_proactive_fetching = true;
            let ds = D::create(D::sql_persistence_options(opt), Default::default(), false)
                .await
                .unwrap();
            let mut tx = ds.write().await.unwrap();
            for leaf in &leaves {
                tx.insert_leaf(leaf).await.unwrap();
            }
            // Genesis too, so the only missing blocks are the non-empty heights: its payload
            // commitment is its own, so it dedups with nothing and would otherwise read as one
            // more missing run of its own.
            tx.insert_block(&blocks[0]).await.unwrap();
            tx.insert_block(empty[0]).await.unwrap();
            tx.commit().await.unwrap();

            // Read the shape back rather than over HTTP, where the scanner could have run first.
            // The missing blocks are exactly the non-empty heights now, so more than one run is
            // the fragmentation this whole path exists for; one contiguous gap would be a much
            // easier case.
            let status = ds.sync_status().await.unwrap();
            let missing_runs = status
                .blocks
                .ranges
                .iter()
                .filter(|range| range.status == SyncStatus::Missing)
                .count();
            assert!(
                missing_runs > 1,
                "missing set is not fragmented: {status:#?}"
            );
            assert!(status.vid_common.missing > 0, "{status:#?}");
        }

        // Back as a query node whose service fetches from node 0 the way a production node fetches
        // from its configured peers. Consensus is not restarted: a decided leaf would have the node
        // chase parents one at a time, and that is not the path under test.
        let mut late_db = D::tmp_options(&dbs[LATE]);
        late_db.proactive_scan_interval = Some(Duration::from_secs(1));
        // A ranges request that cannot be served costs this much before the per-chunk fallback, and the
        // 120 second default would not fit in the budget below.
        late_db.proactive_fetch_timeout = Some(Duration::from_secs(5));
        // The sync status the scanner reads and the endpoint serves is cached for five minutes by
        // default, which would hide the catch-up from both for the whole test.
        late_db.sync_status_ttl = Some(Duration::from_secs(1));
        // Chunks smaller than the gap, so the missing runs pack into several requests.
        late_db.proactive_scan_chunk_size = Some(4);
        let api = Options::with_port(late_port).query_sql(
            Query {
                peers: vec![peer_url.clone()],
                ..Default::default()
            },
            late_db,
        );
        let cfg = network.cfg.clone();
        let upgrades_map = cfg.upgrades();
        let persistence = <D as TestableSequencerDataSource>::persistence_options(&dbs[LATE]);
        let catchup = state_peers();
        let _late = api
            .serve(|metrics, consumer, storage, _| {
                async move {
                    Ok(cfg
                        .init_node(
                            LATE,
                            ValidatedState::default(),
                            persistence,
                            Some(catchup),
                            storage,
                            &*metrics,
                            STAKE_TABLE_CAPACITY_FOR_TEST,
                            consumer,
                            TEST_UPGRADE,
                            upgrades_map,
                        )
                        .await)
                }
                .boxed()
            })
            .await
            .unwrap();

        let client: Client<ClientErr, SequencerApiVersion> =
            Client::new(format!("http://localhost:{late_port}").parse().unwrap());
        assert!(client.connect(Some(Duration::from_secs(60))).await);
        let mut last = None;
        let synced = tokio::time::timeout(Duration::from_secs(180), async {
            loop {
                if let Ok(status) = client
                    .get::<SyncStatusQueryData>("node/sync-status")
                    .send()
                    .await
                {
                    if status.is_fully_synced() {
                        return;
                    }
                    tracing::info!(?status, height, "waiting for the late node to catch up");
                    last = Some(status);
                }
                sleep(Duration::from_secs(1)).await;
            }
        })
        .await;
        assert!(
            synced.is_ok(),
            "late node did not catch its query service up from its peer; last status {last:#?}"
        );

        for h in 0..=height {
            let (ours, theirs) = try_join!(
                client
                    .get::<BlockQueryData<SeqTypes>>(&format!("availability/block/{h}"))
                    .send(),
                peer.get::<BlockQueryData<SeqTypes>>(&format!("availability/block/{h}"))
                    .send(),
            )
            .unwrap();
            assert_eq!(ours, theirs);
            let (ours, theirs) = try_join!(
                client
                    .get::<VidCommonQueryData<SeqTypes>>(&format!("availability/vid/common/{h}"))
                    .send(),
                peer.get::<VidCommonQueryData<SeqTypes>>(&format!("availability/vid/common/{h}"))
                    .send(),
            )
            .unwrap();
            assert_eq!(ours, theirs);
        }

        let export = reqwest::get(format!("http://localhost:{late_port}/v1/status/metrics"))
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(
            metric_value(&export, "light_client_verification_failures"),
            Some(0.0),
            "{export}"
        );
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_chain_config_catchup() {
        // Only node 0 starts with the full chain config; every other node holds just its
        // commitment and must fetch the config from node 0.
        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");

        const NUM_NODES: usize = 5;
        let builder = TestNetworkConfigBuilder::<NUM_NODES, _, _>::with_num_nodes()
            .api_config(Options::from(options::Http {
                port,
                max_connections: None,
                tonic_port: None,
            }))
            .catchups(std::array::from_fn(|_| {
                StatePeers::<StaticVersion<0, 1>>::from_urls(
                    vec![format!("http://localhost:{port}").parse().unwrap()],
                    Default::default(),
                    Duration::from_secs(2),
                    &NoMetrics,
                )
            }))
            .network_config(TestConfigBuilder::default().build())
            .pos_hook(
                DelegationConfig::MultipleDelegators,
                StakeTableContractVersion::V3,
                TEST_UPGRADE,
            )
            .await
            .unwrap();

        // Differ from the default so a node can't get it from its own instance state.
        let cf = ChainConfig {
            max_block_size: 300.into(),
            ..builder.chain_config()
        };
        let commitment_only = ValidatedState {
            chain_config: cf.commit().into(),
            ..Default::default()
        };
        let mut states = std::array::from_fn(|_| commitment_only.clone());
        states[0] = ValidatedState {
            chain_config: cf.into(),
            ..Default::default()
        };
        let config = builder.states(states).genesis_chain_config(cf).build();

        let mut network = TestNetwork::new(config, TEST_UPGRADE).await;

        // Wait for a few blocks to be decided.
        network
            .server
            .event_stream()
            .filter(|event| future::ready(decided_leaves(event).is_some()))
            .take(3)
            .collect::<Vec<_>>()
            .await;

        for node in std::iter::once(&network.server).chain(&network.peers) {
            let state = node.consensus_handle().decided_state().await.unwrap();

            assert_eq!(state.chain_config.resolve().unwrap(), cf)
        }

        network.server.shut_down().await;
        drop(network);
    }

    /// A coordinator that dies is not papered over: `join` returns so the node exits, and the
    /// readers fail instead of serving the resting state as if the chain had stopped.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_dead_coordinator_is_visible() {
        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let config = TestNetworkConfigBuilder::default()
            .api_config(Options::with_port(port))
            .network_config(TestConfigBuilder::default().build())
            .build();
        let mut network = TestNetwork::new(config, TEST_UPGRADE).await;
        let node = &mut network.peers[0];
        while node.decided_leaf().await.height() < 1 {
            sleep(Duration::from_millis(100)).await;
        }

        let handle = node.consensus_handle();
        handle.kill_coordinator();

        timeout(Duration::from_secs(10), node.join())
            .await
            .expect("join did not return after the coordinator died");
        let read = tokio::spawn(async move { handle.decided_leaf().await }).await;
        assert!(
            read.is_err_and(|err| err.is_panic()),
            "a dead coordinator was served from the resting state"
        );
    }

    /// While the current epoch is unknown, the `current` stake table endpoints serve the genesis
    /// tables with no epoch. A dead coordinator is one way a node loses its current epoch.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_current_stake_tables_serve_genesis_without_current_epoch() {
        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let (storage, persistence) = node_storage::<Sqlite, 2>().await;
        let config = TestNetworkConfigBuilder::with_num_nodes()
            .api_config(Sqlite::options(&storage[0], Options::with_port(port)))
            .network_config(TestConfigBuilder::default().build())
            .persistences(persistence)
            .build();
        let network = TestNetwork::new(config, TEST_UPGRADE).await;
        // The kill does nothing until the coordinator runs, which a decided leaf proves.
        while network.server.decided_leaf().await.height() < 1 {
            sleep(Duration::from_millis(100)).await;
        }

        let handle = network.server.consensus_handle();
        handle.kill_coordinator();
        timeout(Duration::from_secs(10), handle.stopped())
            .await
            .expect("the coordinator did not stop after it was killed");
        assert_eq!(handle.current_epoch().await, None, "current epoch");

        let client: Client<ClientErr, StaticVersion<0, 1>> =
            Client::new(format!("http://localhost:{port}").parse().unwrap());
        // Every genesis member has stake, so the genesis tables are the configured ones.
        let genesis = network.cfg.hotshot_config();
        for (route, expected) in [
            ("node/stake-table/current", &genesis.known_nodes_with_stake),
            ("node/da-stake-table/current", &genesis.known_da_nodes),
        ] {
            let current: StakeTableWithEpochNumber<SeqTypes> = client
                .get(route)
                .send()
                .await
                .unwrap_or_else(|err| panic!("{route}: {err}"));
            assert_eq!(current.epoch, None, "{route}: epoch");
            assert_eq!(&current.stake_table, expected, "{route}: stake table");
        }
    }

    /// After shutdown the readers serve the coordinator's last decide, not the anchor the node
    /// started from, and the leaf and state they serve belong to the same block.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_shut_down_keeps_last_decided_leaf_and_state() {
        const HEIGHT: u64 = 5;
        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let config = TestNetworkConfigBuilder::default()
            .api_config(Options::with_port(port))
            .network_config(TestConfigBuilder::default().build())
            .build();
        let network = TestNetwork::new(config, TEST_UPGRADE).await;
        let node = &network.peers[0];
        while node.decided_leaf().await.height() < HEIGHT {
            sleep(Duration::from_millis(100)).await;
        }

        node.shutdown_consensus().await;

        let leaf = node.decided_leaf().await;
        let state = node.decided_state().await.expect("state after shutdown");
        assert!(
            leaf.height() >= HEIGHT,
            "anchor served instead of the last decide"
        );
        // The state at height `h` holds the commitments of the `h` headers before it.
        assert_eq!(
            state.block_merkle_tree.num_leaves(),
            leaf.height(),
            "state does not belong to the resting leaf"
        );
    }

    /// A node shut down before it ever started consensus stays stopped: a later read serves the
    /// anchor instead of lazily starting the coordinator after shutdown.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_shut_down_before_start_keeps_consensus_stopped() {
        const NUM_NODES: usize = 3;
        const LATE: usize = NUM_NODES - 1;
        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let config = TestNetworkConfigBuilder::<NUM_NODES, _, _>::with_num_nodes()
            .api_config(Options::with_port(port))
            .network_config(TestConfigBuilder::default().build())
            .deferred_start(&[LATE])
            .build();
        let network = TestNetwork::new(config, TEST_UPGRADE).await;

        let late = network
            .cfg
            .init_node(
                LATE,
                network.genesis_state(LATE),
                no_storage::Options,
                Some(NullStateCatchup::default()),
                None,
                &NoMetrics,
                STAKE_TABLE_CAPACITY_FOR_TEST,
                NullEventConsumer,
                TEST_UPGRADE,
                network.cfg.upgrades(),
            )
            .await;
        let handle = late.consensus_handle();

        // No read before the shutdown: a read would lazily start consensus.
        late.shutdown_consensus().await;

        assert_eq!(late.decided_leaf().await.height(), 0, "not the anchor");
        assert!(
            handle.client_api().await.is_none(),
            "a read started consensus after shutdown"
        );
        handle.start_consensus().await;
        assert!(
            handle.client_api().await.is_none(),
            "consensus restarted after shutdown"
        );
    }

    /// A genesis file whose base version predates the new protocol, as a custom genesis left at
    /// the previous base is.
    const PRE_NEW_PROTOCOL_UPGRADE: Upgrade =
        Upgrade::new(EPOCH_REWARD_VERSION, NEW_PROTOCOL_VERSION);

    /// Initializes a node from `persistence` with [`PRE_NEW_PROTOCOL_UPGRADE`], without starting
    /// its consensus. The network is returned with the result because it owns the L1 the node
    /// talks to.
    async fn try_init_pre_new_protocol_node<P: PersistenceOptions>(
        persistence: P,
    ) -> (
        TestNetwork<no_storage::Options, 2>,
        anyhow::Result<SequencerContext<P::Persistence>>,
    ) {
        const NUM_NODES: usize = 2;
        const LATE: usize = NUM_NODES - 1;
        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let config = TestNetworkConfigBuilder::<NUM_NODES, _, _>::with_num_nodes()
            .api_config(Options::with_port(port))
            .network_config(TestConfigBuilder::default().build())
            .deferred_start(&[LATE])
            .build();
        let network = TestNetwork::new(config, TEST_UPGRADE).await;
        let node = network
            .cfg
            .try_init_node(
                LATE,
                network.genesis_state(LATE),
                persistence,
                Some(NullStateCatchup::default()),
                None,
                &NoMetrics,
                STAKE_TABLE_CAPACITY_FOR_TEST,
                NullEventConsumer,
                PRE_NEW_PROTOCOL_UPGRADE,
                network.cfg.upgrades(),
            )
            .await;
        (network, node)
    }

    /// With no decided upgrade, a chain at a base version before the new protocol is refused:
    /// this node runs no other consensus.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_init_refuses_undecided_pre_new_protocol_base() {
        let (_network, node) = try_init_pre_new_protocol_node(no_storage::Options).await;
        let err = node.expect_err("a chain before the new protocol started");
        assert!(
            format!("{err:#}").contains("predates the new protocol"),
            "unexpected error: {err:#}"
        );
    }

    /// The gate checks the version the chain decided, not the configured base: storage holding
    /// the decided upgrade to the new protocol starts even though genesis still says the old base.
    #[apply(sql_data_sources)]
    async fn test_init_starts_decided_new_protocol_from_older_base<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) {
        let storage = D::create_storage().await;
        let mut persistence = <D as TestableSequencerDataSource>::persistence_options(&storage);
        let decided = {
            let data = UpgradeProposalData {
                old_version: PRE_NEW_PROTOCOL_UPGRADE.base,
                new_version: PRE_NEW_PROTOCOL_UPGRADE.target,
                decide_by: ViewNumber::genesis(),
                new_version_hash: Default::default(),
                old_version_last_view: ViewNumber::genesis(),
                new_version_first_view: ViewNumber::genesis(),
            };
            UpgradeCertificate::<SeqTypes>::new(
                data.clone(),
                data.commit(),
                ViewNumber::genesis(),
                Default::default(),
                Default::default(),
            )
        };
        persistence
            .create()
            .await
            .unwrap()
            .store_upgrade_certificate(Some(decided.clone()))
            .await
            .unwrap();

        let (_network, node) = try_init_pre_new_protocol_node(persistence).await;
        let node = node.expect("a decided upgrade to the new protocol starts");
        assert_eq!(
            node.upgrade_lock().decided_upgrade_cert(),
            Some(decided),
            "the restored lock lost the decided upgrade"
        );
        node.shutdown_consensus().await;
    }

    #[apply(sql_data_sources)]
    pub(crate) async fn test_restart<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        const NUM_NODES: usize = 5;
        // Initialize nodes.
        let storage = join_all((0..NUM_NODES).map(|_| D::create_storage())).await;
        let persistence: [_; NUM_NODES] = storage
            .iter()
            .map(<D as TestableSequencerDataSource>::persistence_options)
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let config = TestNetworkConfigBuilder::default()
            .api_config(D::options(&storage[0], Options::with_port(port)))
            .persistences(persistence.clone())
            .network_config(TestConfigBuilder::default().build())
            .build();
        let mut network = TestNetwork::new(config, TEST_UPGRADE).await;

        // Connect client.
        let client: Client<ClientErr, SequencerApiVersion> =
            Client::new(format!("http://localhost:{port}").parse().unwrap());
        client.connect(None).await;
        tracing::info!(port, "server running");

        // Wait until some blocks have been decided.
        client
            .socket("availability/stream/blocks/0")
            .subscribe::<BlockQueryData<SeqTypes>>()
            .await
            .unwrap()
            .take(3)
            .collect::<Vec<_>>()
            .await;

        // Shut down the consensus nodes.
        tracing::info!("shutting down nodes");
        network.stop_consensus().await;

        // Get the block height we reached.
        let height = client
            .get::<usize>("status/block-height")
            .send()
            .await
            .unwrap();
        tracing::info!("decided {height} blocks before shutting down");

        // Get the decided chain, so we can check consistency after the restart.
        let chain: Vec<LeafQueryData<SeqTypes>> = client
            .socket("availability/stream/leaves/0")
            .subscribe()
            .await
            .unwrap()
            .take(height)
            .try_collect()
            .await
            .unwrap();
        let decided_view = chain.last().unwrap().leaf().view_number();

        // Get the most recent state, for catchup.

        let state = network.server.decided_state().await.unwrap();
        tracing::info!(?decided_view, ?state, "consensus state");

        // Fully shut down the API servers.
        drop(network);

        // Start up again, resuming from the last decided leaf.
        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");

        let config = TestNetworkConfigBuilder::default()
            .api_config(D::options(&storage[0], Options::with_port(port)))
            .persistences(persistence)
            .catchups(std::array::from_fn(|_| {
                // Catchup using node 0 as a peer. Node 0 was running the archival state service
                // before the restart, so it should be able to resume without catching up by loading
                // state from storage.
                StatePeers::<StaticVersion<0, 1>>::from_urls(
                    vec![format!("http://localhost:{port}").parse().unwrap()],
                    Default::default(),
                    Duration::from_secs(2),
                    &NoMetrics,
                )
            }))
            .network_config(TestConfigBuilder::default().build())
            .build();
        let _network = TestNetwork::new(config, TEST_UPGRADE).await;
        let client: Client<ClientErr, StaticVersion<0, 1>> =
            Client::new(format!("http://localhost:{port}").parse().unwrap());
        client.connect(None).await;
        tracing::info!(port, "server running");

        // Make sure we can decide new blocks after the restart.
        tracing::info!("waiting for decide, height {height}");
        let new_leaf: LeafQueryData<SeqTypes> = client
            .socket(&format!("availability/stream/leaves/{height}"))
            .subscribe()
            .await
            .unwrap()
            .next()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(new_leaf.height(), height as u64);
        assert_eq!(
            new_leaf.leaf().parent_commitment(),
            chain[height - 1].hash()
        );

        // Ensure the new chain is consistent with the old chain.
        let new_chain: Vec<LeafQueryData<SeqTypes>> = client
            .socket("availability/stream/leaves/0")
            .subscribe()
            .await
            .unwrap()
            .take(height)
            .try_collect()
            .await
            .unwrap();
        assert_eq!(chain, new_chain);
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_fetch_config() {
        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let url: Url = format!("http://localhost:{port}").parse().unwrap();
        let client: Client<ClientErr, StaticVersion<0, 1>> = Client::new(url.clone());

        let options = Options::with_port(port).config(Default::default());
        let network_config = TestConfigBuilder::default().build();
        let config = TestNetworkConfigBuilder::default()
            .api_config(options)
            .network_config(network_config)
            .build();
        let network = TestNetwork::new(config, TEST_UPGRADE).await;
        client.connect(None).await;

        // Fetch a network config from the API server. The first peer URL is bogus, to test the
        // failure/retry case.
        let peers = StatePeers::<StaticVersion<0, 1>>::from_urls(
            vec!["https://notarealnode.network".parse().unwrap(), url],
            Default::default(),
            Duration::from_secs(2),
            &NoMetrics,
        );

        // Fetch the config from node 1, a different node than the one running the service.
        let validator =
            ValidatorConfig::generated_from_seed_indexed([0; 32], 1, U256::from(1), false);
        let config = peers.fetch_config(validator.clone()).await.unwrap();

        // Check the node-specific information in the recovered config is correct.
        assert_eq!(config.node_index, 1);

        // Check the public information is also correct (with respect to the node that actually
        // served the config, for public keys).
        pretty_assertions::assert_eq!(
            serde_json::to_value(PublicHotShotConfig::from(config.config)).unwrap(),
            serde_json::to_value(PublicHotShotConfig::from(
                network.cfg.hotshot_config().clone()
            ))
            .unwrap()
        );
    }

    #[apply(sql_data_sources)]
    async fn test_pos_rewards_basic<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        // A single validator that is also its only delegator leads every block, so the rewards
        // for an epoch, applied at the last block of the next one, all go to it.
        const EPOCH_HEIGHT: u64 = 10;
        const NUM_NODES: usize = 1;

        let network_config = TestConfigBuilder::default()
            .epoch_height(EPOCH_HEIGHT)
            .build();
        let api_port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let (storage, persistence) = node_storage::<D, NUM_NODES>().await;

        let config = TestNetworkConfigBuilder::with_num_nodes()
            .api_config(D::options(&storage[0], Options::with_port(api_port)))
            .network_config(network_config.clone())
            .persistences(persistence.clone())
            .pos_hook(
                DelegationConfig::VariableAmounts,
                StakeTableContractVersion::V3,
                TEST_UPGRADE,
            )
            .await
            .unwrap()
            .build();

        let network = TestNetwork::new(config, TEST_UPGRADE).await;
        let client: Client<ClientErr, SequencerApiVersion> =
            Client::new(format!("http://localhost:{api_port}").parse().unwrap());

        // The first rewards are for epoch 3, applied at the last block of epoch 4.
        let first_boundary = 4 * EPOCH_HEIGHT;
        wait_until_block_height(&client, "reward-state-v2/block-height", first_boundary).await;

        let address = network_config.staking_priv_keys()[0].signer.address();
        let block_reward = network
            .server
            .node_state()
            .coordinator
            .membership()
            .epoch_block_reward(3.into())
            .expect("block reward is not None");

        assert_eq!(
            reward_balance(&client, first_boundary - EPOCH_HEIGHT, address).await,
            U256::ZERO,
            "rewards before the first boundary"
        );
        assert_eq!(
            reward_balance(&client, first_boundary, address).await,
            U256::from(EPOCH_HEIGHT) * block_reward.0,
            "reward amount don't match"
        );

        Ok(())
    }

    #[apply(sql_data_sources)]
    async fn test_cumulative_pos_rewards<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        // Five validators with several delegators each, one of which is also a validator. Across
        // every account, the balances grow only at an epoch's last block, and there by exactly
        // the previous epoch's total: its block reward for each of its blocks.
        const EPOCH_HEIGHT: u64 = 10;
        const NUM_NODES: usize = 5;

        let network_config = TestConfigBuilder::default()
            .epoch_height(EPOCH_HEIGHT)
            .build();
        let api_port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let (storage, persistence) = node_storage::<D, NUM_NODES>().await;

        let config = TestNetworkConfigBuilder::with_num_nodes()
            .api_config(D::options(&storage[0], Options::with_port(api_port)))
            .network_config(network_config)
            .persistences(persistence.clone())
            .build();

        let network = TestNetwork::new(config, TEST_UPGRADE).await;
        let node_state = network.server.node_state();
        let membership = node_state.coordinator.membership();
        let client: Client<ClientErr, SequencerApiVersion> =
            Client::new(format!("http://localhost:{api_port}").parse().unwrap());

        // The boundaries that apply the rewards for epochs 3 and 4.
        let boundaries = [4 * EPOCH_HEIGHT, 5 * EPOCH_HEIGHT];
        wait_until_block_height(&client, "reward-state-v2/block-height", boundaries[1]).await;
        let addresses = reward_addresses(&client, [3, 4]).await;

        let mut prev_total = U256::ZERO;
        for height in [3 * EPOCH_HEIGHT].into_iter().chain(boundaries) {
            let mut total = U256::ZERO;
            for address in &addresses {
                total += reward_balance(&client, height, *address).await;
            }
            let epoch = epoch_from_block_number(height, EPOCH_HEIGHT);
            let expected = if epoch <= 3 {
                U256::ZERO
            } else {
                let block_reward = membership
                    .epoch_block_reward((epoch - 1).into())
                    .expect("block reward is not None");
                U256::from(EPOCH_HEIGHT) * block_reward.0
            };
            assert_eq!(total - prev_total, expected, "rewards applied at {height}");
            prev_total = total;
        }

        Ok(())
    }

    #[apply(sql_data_sources)]
    async fn test_epoch_rewards_per_account<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        // Every account's balance matches the epoch's rewards computed from the leader counts
        // in the header of the epoch's last block: each leader gets its count times the block
        // reward, split between its commission and its delegators by stake. Also checks that
        // each validator's delegations sum to its stake, that the commission is within rounding
        // of its rate, and that the header totals what was distributed.
        const EPOCH_HEIGHT: u64 = 10;
        const NUM_NODES: usize = 5;

        let network_config = TestConfigBuilder::default()
            .epoch_height(EPOCH_HEIGHT)
            .build();
        let api_port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let (storage, persistence) = node_storage::<D, NUM_NODES>().await;

        let config = TestNetworkConfigBuilder::with_num_nodes()
            .api_config(D::options(&storage[0], Options::with_port(api_port)))
            .network_config(network_config)
            .persistences(persistence.clone())
            .build();

        let network = TestNetwork::new(config, TEST_UPGRADE).await;
        let coordinator = network.server.node_state().coordinator;
        let client: Client<ClientErr, SequencerApiVersion> =
            Client::new(format!("http://localhost:{api_port}").parse().unwrap());

        wait_until_block_height(&client, "reward-state-v2/block-height", 5 * EPOCH_HEIGHT).await;

        let mut expected = HashMap::<Address, U256>::new();
        let mut total_distributed = U256::ZERO;
        for epoch in [3, 4] {
            let header: Header = client
                .get(&format!("availability/header/{}", epoch * EPOCH_HEIGHT))
                .send()
                .await?;
            let leader_counts = *header
                .leader_counts()
                .expect("V6 header must have leader_counts");
            let snapshot = coordinator
                .membership()
                .snapshot(epoch.into())
                .expect("snapshot");
            let block_reward = snapshot.epoch_block_reward().expect("block reward");

            for (validator, count) in
                ValidatorLeaderCounts::new(&snapshot, leader_counts)?.active_leaders()
            {
                let delegator_stake_sum: U256 = validator.delegators.values().cloned().sum();
                assert_eq!(delegator_stake_sum, validator.stake);

                let validator_reward = block_reward.0 * U256::from(count);
                let computed = RewardDistributor::new(
                    validator.clone(),
                    RewardAmount(validator_reward),
                    Default::default(),
                )
                .compute_rewards()?;

                let calculated_commission = U256::from(validator.commission)
                    .checked_mul(validator_reward)
                    .context("overflow")?
                    .checked_div(U256::from(COMMISSION_BASIS_POINTS))
                    .context("overflow")?;
                assert!(
                    computed.leader_commission().0 - calculated_commission <= U256::from(10_u64),
                    "commission of {} is off by more than rounding",
                    validator.account
                );

                for (address, amount) in computed.all_rewards() {
                    *expected.entry(address).or_default() += amount.0;
                }
                total_distributed += validator_reward;
            }

            let boundary = (epoch + 1) * EPOCH_HEIGHT;
            for (address, amount) in &expected {
                let balance = client
                    .get::<Option<RewardAmount>>(&format!(
                        "reward-state-v2/reward-balance/{boundary}/{address}"
                    ))
                    .send()
                    .await?
                    .unwrap_or_else(|| panic!("no reward for {address} at {boundary}"));
                assert_eq!(balance.0, *amount, "reward of {address} at {boundary}");
            }
            let boundary_header: Header = client
                .get(&format!("availability/header/{boundary}"))
                .send()
                .await?;
            assert_eq!(
                boundary_header.total_reward_distributed().unwrap().0,
                total_distributed,
                "total distributed at {boundary}"
            );
        }

        Ok(())
    }

    #[apply(sql_data_sources)]
    async fn test_stake_table_duplicate_events_from_contract<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        // TODO(abdul): This test currently uses TestNetwork only for contract deployment and for L1 block number.
        // Once the stake table deployment logic is refactored and isolated, TestNetwork here will be unnecessary

        let epoch_height = 20;

        let network_config = TestConfigBuilder::default()
            .epoch_height(epoch_height)
            .build();

        let api_port = reserve_tcp_port().expect("OS should have ephemeral ports available");

        const NUM_NODES: usize = 5;
        // Initialize nodes.
        let (storage, persistence) = node_storage::<D, NUM_NODES>().await;

        let l1_url = network_config.l1_url();
        let config = TestNetworkConfigBuilder::with_num_nodes()
            .api_config(D::options(&storage[0], Options::with_port(api_port)))
            .network_config(network_config)
            .persistences(persistence.clone())
            .build();

        let network = TestNetwork::new(config, TEST_UPGRADE).await;

        let mut prev_st = None;
        let state = network.server.decided_state().await.unwrap();
        let chain_config = state.chain_config.resolve().expect("resolve chain config");
        let stake_table = chain_config.stake_table_contract.unwrap();

        let l1_client = L1ClientOptions::default()
            .connect(vec![l1_url])
            .expect("failed to connect to l1");

        let client: Client<ClientErr, SequencerApiVersion> =
            Client::new(format!("http://localhost:{api_port}").parse().unwrap());

        let mut headers = client
            .socket("availability/stream/headers/0")
            .subscribe::<Header>()
            .await
            .unwrap();

        let mut target_bh = 0;
        while let Some(header) = headers.next().await {
            let header = header.unwrap();
            println!("got header with height {}", header.height());
            if header.height() == 0 {
                continue;
            }
            let l1_block = header.l1_finalized().expect("l1 block not found");

            let sorted_events = Fetcher::fetch_events_from_contract(
                l1_client.clone(),
                stake_table,
                None,
                l1_block.number(),
            )
            .await?;

            let mut sorted_dedup_removed = sorted_events.clone();
            sorted_dedup_removed.dedup();

            assert_eq!(
                sorted_events.len(),
                sorted_dedup_removed.len(),
                "duplicates found"
            );

            // This also checks if there is a duplicate registration
            let stake_table =
                validators_from_l1_events(sorted_events.into_iter().map(|(_, e)| e)).unwrap();
            if let Some(prev_st) = prev_st {
                assert_eq!(stake_table, prev_st);
            }

            prev_st = Some(stake_table);

            if target_bh == 100 {
                break;
            }

            target_bh = header.height();
        }

        Ok(())
    }

    /// Every validator account and delegator registered in these epochs.
    async fn reward_addresses(
        client: &Client<ClientErr, SequencerApiVersion>,
        epochs: impl IntoIterator<Item = u64>,
    ) -> HashSet<Address> {
        let mut addresses = HashSet::new();
        for epoch in epochs {
            let validators = client
                .get::<AuthenticatedValidatorMap>(&format!("node/validators/{epoch}"))
                .send()
                .await
                .expect("failed to get validators");
            for v in validators.values() {
                addresses.insert(v.account);
                addresses.extend(v.delegators.keys());
            }
        }
        addresses
    }

    /// The node stores reward proofs only for the accounts in the tree, so an account without
    /// rewards at `height` is a 404 rather than a zero balance.
    async fn reward_balance(
        client: &Client<ClientErr, SequencerApiVersion>,
        height: u64,
        address: Address,
    ) -> U256 {
        match client
            .get::<RewardAmount>(&format!(
                "reward-state-v2/reward-balance/{height}/{address}"
            ))
            .send()
            .await
        {
            Ok(amount) => amount.0,
            Err(err) if err.status == StatusCode::NOT_FOUND => U256::ZERO,
            Err(err) => panic!("reward balance of {address} at {height}: {err}"),
        }
    }

    /// From 0.3 to 0.5 every block paid its leader's commission and delegators, which only legacy
    /// consensus produced; the v4 chain's commissions change in epoch 2.
    #[apply(sql_data_sources)]
    async fn test_legacy_block_rewards<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        let chain = LegacyChain::load("v4")?;
        let replay = chain.replay::<D>().await?;
        let client = &replay.client;
        let epoch_height = chain.epoch_height();
        let coordinator = replay.node.node_state().coordinator;
        let membership = coordinator.membership();

        let mut expected = HashMap::<Address, U256>::new();
        let mut total_distributed = U256::ZERO;
        let mut validators_by_epoch = HashMap::<u64, AuthenticatedValidatorMap>::new();
        let mut paid_commissions = HashMap::<Address, HashSet<u16>>::new();
        for recorded in &chain.blocks[1..] {
            let leaf = recorded.leaf.leaf();
            let header = leaf.block_header();
            let height = header.height();
            let epoch = EpochNumber::new(epoch_from_block_number(height, epoch_height));
            if let std::collections::hash_map::Entry::Vacant(entry) =
                validators_by_epoch.entry(*epoch)
            {
                entry.insert(
                    client
                        .get(&format!("node/validators/{epoch}"))
                        .send()
                        .await?,
                );
            }
            let validators = &validators_by_epoch[&*epoch];

            match membership.epoch_block_reward(epoch) {
                None => ensure!(*epoch <= 2, "epoch {epoch} pays no block reward"),
                Some(block_reward) => {
                    let snapshot = membership.snapshot(epoch).context("snapshot")?;
                    let leader = snapshot.leader(leaf.view_number()).expect("leader");
                    let account = snapshot
                        .validator_config(&leader)
                        .expect("leader config")
                        .account;
                    let leader = validators.get(&account).context("leader not found")?;
                    pay_block_reward(
                        &mut expected,
                        leader,
                        block_reward,
                        RewardAmount(total_distributed),
                    )?;
                    total_distributed += block_reward.0;
                    paid_commissions
                        .entry(account)
                        .or_default()
                        .insert(leader.commission);
                },
            }
            ensure!(
                header.total_reward_distributed().unwrap().0 == total_distributed,
                "total_reward_distributed at {height}"
            );
            assert_stakers_balances(client, height, validators, &expected).await?;
        }
        ensure!(!total_distributed.is_zero(), "the chain paid no rewards");
        ensure!(
            paid_commissions.values().any(|seen| seen.len() > 1),
            "no leader was paid at two different commissions"
        );
        Ok(())
    }

    /// Adds what one block pays `leader`'s commission and delegators to `balances`.
    /// `distributed_before` is the chain's total before this block, as the parent header has it.
    fn pay_block_reward(
        balances: &mut HashMap<Address, U256>,
        leader: &AuthenticatedValidator<BLSPubKey>,
        block_reward: RewardAmount,
        distributed_before: RewardAmount,
    ) -> anyhow::Result<()> {
        let delegated: U256 = leader.delegators.values().cloned().sum();
        ensure!(delegated == leader.stake, "delegations add up to the stake");

        let rewards = RewardDistributor::new(leader.clone(), block_reward, distributed_before)
            .compute_rewards()?;
        let commission =
            U256::from(leader.commission) * block_reward.0 / U256::from(COMMISSION_BASIS_POINTS);
        // The leader also gets what flooring each delegator's share left over.
        ensure!(
            rewards.leader_commission().0 - commission <= U256::from(leader.delegators.len()),
            "commission {} is not {commission}",
            rewards.leader_commission().0
        );

        for (address, amount) in rewards.delegators().clone() {
            *balances.entry(address).or_default() += amount.0;
        }
        *balances.entry(leader.account).or_default() += rewards.leader_commission().0;
        Ok(())
    }

    /// Checks every validator's and delegator's balance in the v2 reward tree at `height`.
    async fn assert_stakers_balances(
        client: &Client<ClientErr, SequencerApiVersion>,
        height: u64,
        validators: &AuthenticatedValidatorMap,
        expected: &HashMap<Address, U256>,
    ) -> anyhow::Result<()> {
        let stakers = validators
            .values()
            .flat_map(|v| v.delegators.keys().copied().chain([v.account]))
            .chain(expected.keys().copied())
            .collect::<HashSet<_>>();
        for staker in stakers {
            let balance = match client
                .get::<RewardAmount>(&format!("reward-state-v2/reward-balance/{height}/{staker}"))
                .send()
                .await
            {
                Ok(amount) => Some(amount.0),
                // Not in the tree yet.
                Err(err) if err.status == StatusCode::NOT_FOUND => None,
                Err(err) => bail!("reward balance of {staker} at {height}: {err}"),
            };
            ensure!(
                balance == expected.get(&staker).copied(),
                "balance of {staker} at {height}: {balance:?}, expected {:?}",
                expected.get(&staker)
            );
        }
        Ok(())
    }

    /// Stakers claim rewards earned before 0.5 with proofs against those blocks' v2 reward roots.
    #[apply(sql_data_sources)]
    async fn test_legacy_reward_queries<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        let chain = LegacyChain::load("v4")?;
        let replay = chain.replay::<D>().await?;
        let client = &replay.client;
        let tip = chain.tip();
        let root = chain
            .blocks
            .last()
            .unwrap()
            .leaf
            .header()
            .reward_merkle_tree_root();
        let root = root
            .right()
            .context("v4 headers commit to the v2 reward tree")?;

        let stakers = all_stakers(client, &chain).await?;
        let mut balances = vec![];
        for staker in stakers {
            let res: RewardAccountQueryDataV2 = client
                .get(&format!("reward-state-v2/proof/{tip}/{staker}"))
                .send()
                .await?;
            ensure!(res.proof.verify(&root)? == res.balance, "proof of {staker}");
            if res.balance.is_zero() {
                continue;
            }
            let claim: RewardClaimInput = client
                .get(&format!(
                    "reward-state-v2/reward-claim-input/{tip}/{staker}"
                ))
                .send()
                .await?;
            ensure!(
                claim.lifetime_rewards == res.balance,
                "claim of {staker} pays its proven balance"
            );
            // The contract rebuilds the root from these siblings, so they must be the proof's.
            let siblings: RewardProofSiblings = res.proof.clone().try_into()?;
            ensure!(
                RewardAuthData::try_from(claim.auth_data)? == RewardAuthData::new(siblings),
                "claim of {staker} carries its proof"
            );
            balances.push((RewardAccountV2(staker), RewardAmount(res.balance)));
        }
        ensure!(!balances.is_empty(), "the chain paid no rewards");

        balances.sort_by_key(|(account, _)| std::cmp::Reverse(*account));
        let page: Vec<(RewardAccountV2, RewardAmount)> = client
            .get(&format!("reward-state-v2/reward-amounts/{tip}/0/10000"))
            .send()
            .await?;
        ensure!(page == balances, "reward page {page:?}");

        let coordinator = replay.node.node_state().coordinator;
        for epoch in 3..=chain.last_epoch() {
            let reward: Option<RewardAmount> = client
                .get(&format!("node/block-reward/epoch/{epoch}"))
                .send()
                .await?;
            let expected = coordinator
                .membership()
                .epoch_block_reward(EpochNumber::new(epoch));
            ensure!(reward == expected, "block reward of epoch {epoch}");
        }
        Ok(())
    }

    /// Every validator and delegator of every epoch of `chain`.
    async fn all_stakers(
        client: &Client<ClientErr, SequencerApiVersion>,
        chain: &LegacyChain,
    ) -> anyhow::Result<HashSet<Address>> {
        let last_epoch = chain.last_epoch();
        let mut stakers = HashSet::new();
        for epoch in 1..=last_epoch {
            let validators: AuthenticatedValidatorMap = client
                .get(&format!("node/validators/{epoch}"))
                .send()
                .await?;
            for v in validators.values() {
                stakers.insert(v.account);
                stakers.extend(v.delegators.keys());
            }
        }
        Ok(stakers)
    }

    #[apply(sql_data_sources)]
    async fn test_epoch_reward_distribution_basic<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        const EPOCH_HEIGHT: u64 = 10;
        const NUM_NODES: usize = 5;

        let network_config = TestConfigBuilder::default()
            .epoch_height(EPOCH_HEIGHT)
            .build();

        let api_port = reserve_tcp_port().expect("No ports free for query service");

        let (storage, persistence) = node_storage::<D, NUM_NODES>().await;

        let config = TestNetworkConfigBuilder::with_num_nodes()
            .api_config(D::options(&storage[0], Options::with_port(api_port)))
            .network_config(network_config)
            .persistences(persistence.clone())
            .build();

        let _network = TestNetwork::new(config, TEST_UPGRADE).await;
        let client: Client<ClientErr, SequencerApiVersion> =
            Client::new(format!("http://localhost:{api_port}").parse().unwrap());

        // Wait for chain to reach epoch 5
        let height_client: Client<ClientErr, StaticVersion<0, 1>> =
            Client::new(format!("http://localhost:{api_port}").parse().unwrap());
        wait_until_block_height(&height_client, "node/block-height", EPOCH_HEIGHT * 5).await;

        let mut leaves = client
            .socket("availability/stream/leaves/0")
            .subscribe::<LeafQueryData<SeqTypes>>()
            .await
            .unwrap();

        // Epochs 1-3: verify no rewards
        while let Some(leaf) = leaves.next().await {
            let leaf = leaf.unwrap();
            let header = leaf.header();
            let height = header.height();

            let total_distributed = header.total_reward_distributed().unwrap();
            assert_eq!(
                total_distributed.0,
                U256::ZERO,
                "epochs 1-3 should have no rewards, height={height}"
            );

            if height == EPOCH_HEIGHT * 3 {
                break;
            }
        }

        while let Some(leaf) = leaves.next().await {
            let leaf = leaf.unwrap();
            let header = leaf.header();
            let height = header.height();

            if height == EPOCH_HEIGHT * 4 {
                let total_distributed = header.total_reward_distributed().unwrap();
                assert!(total_distributed.0 > U256::ZERO,);
                break;
            }
        }

        while let Some(leaf) = leaves.next().await {
            let leaf = leaf.unwrap();
            let header = leaf.header();
            let height = header.height();

            if height == EPOCH_HEIGHT * 5 {
                let total_distributed = header.total_reward_distributed().unwrap();
                assert!(total_distributed.0 > U256::ZERO,);
                break;
            }
        }

        Ok(())
    }

    /// Run a `TestNetwork` based directly on the new protocol version (V0_6,
    /// no upgrade/cutover) and verify it produces blocks from genesis.
    #[apply(sql_data_sources)]
    async fn test_new_protocol_produces_blocks<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        const EPOCH_HEIGHT: u64 = 100;
        const NUM_NODES: usize = 5;
        const TARGET_BLOCK_HEIGHT: u64 = 100;

        let network_config = TestConfigBuilder::default()
            .epoch_height(EPOCH_HEIGHT)
            .epoch_start_block(0)
            .build();

        let api_port = reserve_tcp_port().expect("No ports free for query service");

        let (storage, persistence) = node_storage::<D, NUM_NODES>().await;

        let config = TestNetworkConfigBuilder::<NUM_NODES, _, _>::with_num_nodes()
            .api_config(D::options(&storage[0], Options::with_port(api_port)))
            .network_config(network_config)
            .persistences(persistence)
            .build();

        let _network = TestNetwork::new(config, TEST_UPGRADE).await;

        let client: Client<ClientErr, SequencerApiVersion> =
            Client::new(format!("http://localhost:{api_port}").parse().unwrap());
        client.connect(Some(Duration::from_secs(30))).await;

        let mut leaves = client
            .socket("availability/stream/leaves/0")
            .subscribe::<LeafQueryData<SeqTypes>>()
            .await
            .expect("subscribe to leaf stream");

        let mut height = 0;
        while let Some(leaf) = leaves.next().await {
            let leaf = leaf.expect("leaf stream yielded an error");
            let header = leaf.header();
            height = header.height();

            if height > 0 {
                assert_eq!(
                    header.version(),
                    NEW_PROTOCOL_VERSION,
                    "block {height} should be produced under the new protocol version",
                );
            }

            if height >= TARGET_BLOCK_HEIGHT {
                break;
            }
        }

        assert!(
            height >= TARGET_BLOCK_HEIGHT,
            "expected at least {TARGET_BLOCK_HEIGHT} blocks, got {height} (leaf stream ended \
             early)",
        );

        Ok(())
    }

    /// Run a network on the new protocol from genesis (V0_6) through the
    /// LargeBlock (V0_7) upgrade, whose chain config takes effect with the
    /// version bump.
    #[apply(sql_data_sources)]
    async fn test_new_protocol_large_block_upgrade<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        const EPOCH_HEIGHT: u64 = 10;
        const NUM_NODES: usize = 5;
        const UPGRADE_START_PROPOSING_VIEW: u64 = 30;
        const UPGRADE: Upgrade = Upgrade::new(NEW_PROTOCOL_VERSION, LARGE_BLOCK_VERSION);

        let api_port = reserve_tcp_port().expect("No ports free for query service");
        let url: Url = format!("http://localhost:{api_port}").parse().unwrap();

        let test_config = TestConfigBuilder::<NUM_NODES>::default()
            .epoch_height(EPOCH_HEIGHT)
            .epoch_start_block(0)
            .set_upgrades(LARGE_BLOCK_VERSION)
            .await
            .upgrade_proposing_views(UPGRADE_START_PROPOSING_VIEW, 1000)
            .build();

        test_config
            .anvil()
            .expect("TestConfigBuilder starts an anvil")
            .anvil_set_interval_mining(1)
            .await
            .expect("interval mining");

        // The genesis chain config differs from the upgrade's only in
        // `max_block_size`.
        let upgrade_chain_config = test_config
            .get_upgrade_map()
            .chain_config(LARGE_BLOCK_VERSION)
            .expect("large block upgrade sets the chain config");
        let genesis_chain_config = ChainConfig {
            max_block_size: ChainConfig::default().max_block_size,
            ..upgrade_chain_config
        };
        assert_ne!(
            genesis_chain_config.max_block_size,
            upgrade_chain_config.max_block_size
        );
        let genesis_state = ValidatedState {
            chain_config: genesis_chain_config.into(),
            ..Default::default()
        };

        let (storage, persistence) = node_storage::<D, NUM_NODES>().await;

        let config = TestNetworkConfigBuilder::<NUM_NODES, _, _>::with_num_nodes()
            .api_config(D::options(&storage[0], Options::with_port(api_port)))
            .persistences(persistence)
            .states(std::array::from_fn(|_| genesis_state.clone()))
            .catchups(std::array::from_fn(|_| {
                StatePeers::<SequencerApiVersion>::from_urls(
                    vec![url.clone()],
                    Default::default(),
                    Duration::from_secs(2),
                    &NoMetrics,
                )
            }))
            .network_config(test_config)
            .build();

        let network = TestNetwork::new(config, UPGRADE).await;
        let client: Client<ClientErr, StaticVersion<0, 1>> = Client::new(url);
        client.connect(None).await;

        let mut leaves = client
            .socket("availability/stream/leaves/0")
            .subscribe::<LeafQueryData<SeqTypes>>()
            .await
            .unwrap();

        // Activation is at the upgrade proposal's view plus
        // `hotshot_new_protocol::upgrade::FINISH_OFFSET` (20).
        let upgrade_height = timeout(Duration::from_secs(600), async {
            loop {
                let leaf = leaves.next().await.unwrap().unwrap();
                if leaf.header().version() >= LARGE_BLOCK_VERSION {
                    assert_eq!(
                        leaf.header().chain_config().commit(),
                        upgrade_chain_config.commit(),
                        "upgraded header must commit to the upgraded chain config"
                    );
                    break leaf.height();
                }
                assert_eq!(
                    leaf.header().chain_config().commit(),
                    genesis_chain_config.commit(),
                    "pre-upgrade header must commit to the genesis chain config"
                );
                tracing::info!(
                    version = %leaf.header().version(),
                    height = leaf.header().height(),
                    view = ?leaf.leaf().view_number(),
                    "waiting for the large-block upgrade"
                );
            }
        })
        .await
        .expect("the network did not upgrade to the large-block version");
        tracing::info!(upgrade_height, "large-block upgrade complete");

        timeout(Duration::from_secs(120), async {
            loop {
                let leaf = leaves.next().await.unwrap().unwrap();
                assert!(leaf.header().version() >= LARGE_BLOCK_VERSION);
                if leaf.height() > upgrade_height + 3 {
                    break;
                }
            }
        })
        .await
        .expect("the network stalled after the upgrade");

        for node in &network.peers {
            let state = node
                .decided_state()
                .await
                .expect("node has a decided state");
            assert_eq!(
                state
                    .chain_config
                    .resolve()
                    .expect("decided state resolves its chain config"),
                upgrade_chain_config,
            );
        }

        Ok(())
    }

    /// Run a network from 0.7 across the upgrade to the signing version (0.8) and the switch
    /// of consensus signatures from BLS to SLH-DSA, driven by L1: while the network runs, the
    /// stake table contract is upgraded to V4 and every validator registers an SLH-DSA key.
    #[apply(sql_data_sources)]
    async fn test_signing_upgrade_with_slh_dsa_keys_from_l1<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        signing_upgrade::run::<D>(None).await
    }

    /// As above, but one validator never registers an SLH-DSA key. The others hold the upgrade
    /// threshold, so the network still upgrades, and goes on without that validator once
    /// committees hold SLH-DSA keys.
    #[apply(sql_data_sources)]
    async fn test_signing_upgrade_drops_validator_without_slh_dsa_key<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        signing_upgrade::run::<D>(Some(4)).await
    }

    /// A network that upgrades to the signing version with SLH-DSA keys registered on L1.
    mod signing_upgrade {
        use espresso_types::{UpgradeMode, UpgradeType, ViewBasedUpgrade};
        use futures::stream::BoxStream;
        use hotshot_types::{
            PeerConfig,
            consensus_signature::ConsensusQc,
            stake_table::upgrade_threshold,
            traits::signature_key::{SchemeId, SignatureKey},
            utils::is_epoch_root,
        };
        use test_helpers::{register_signing_keys, upgrade_stake_table_to_v4};
        use versions::SLH_DSA_VERSION;

        use super::*;

        const NUM_NODES: usize = 5;
        const EPOCH_HEIGHT: u64 = 10;
        const UPGRADE: Upgrade = Upgrade::new(LARGE_BLOCK_VERSION, SLH_DSA_VERSION);
        /// Genesis seeds the committees of epochs 1 and 2, which keep no validator records. From
        /// this epoch on a committee is selected from the contract's events and keeps them.
        const FIRST_EPOCH_WITH_RECORDS: u64 = 3;
        /// For each stretch of the chain the test waits for. All of them take about a minute.
        const TIMEOUT: Duration = Duration::from_secs(240);

        /// Every node but `without_key` registers its SLH-DSA key on L1.
        ///
        /// The upgrade window is open from the first view, as on a network whose validators are
        /// still registering. A vote for this upgrade counts only when the voter's SLH-DSA key
        /// is on its validator record in the vote's epoch, and a registration reaches a record
        /// through the epoch root two epochs earlier, so the upgrade passes only after the
        /// registrations.
        pub(super) async fn run<D: TestableSqlDataSource>(
            without_key: Option<usize>,
        ) -> anyhow::Result<()> {
            let registering: Vec<usize> = (0..NUM_NODES)
                .filter(|node| Some(*node) != without_key)
                .collect();
            let registering = registering.as_slice();
            let mut network = Network::<D>::start(without_key).await?;

            let last_without_keys = FIRST_EPOCH_WITH_RECORDS * EPOCH_HEIGHT;
            network
                .first_decided(
                    "the end of the first epoch with validator records",
                    |leaf| leaf.height() == last_without_keys,
                )
                .await;
            network.assert_no_upgrade_without_keys().await;
            network.assert_stake_can_upgrade(registering).await;

            network.register_keys_on_l1(registering).await?;

            let upgraded = network
                .first_decided("a header of the signing version", is_signing_version)
                .await;
            network.assert_upgraded_on_dual_votes(registering).await;
            let root = network
                .first_decided("an epoch root of the signing version", |leaf| {
                    is_signing_version(leaf) && is_epoch_root(leaf.height(), EPOCH_HEIGHT)
                })
                .await;
            let signing_epoch = epoch_of(&root) + 2;
            network
                .first_decided("the epoch after the first SLH-DSA epoch", |leaf| {
                    epoch_of(leaf) > signing_epoch
                })
                .await;

            network.assert_versions_change_at(upgraded.height());
            network
                .assert_committee_keys_change_at(signing_epoch, registering)
                .await;
            network.assert_certificates_change_at(signing_epoch).await;
            Ok(())
        }

        struct Network<D: TestableSqlDataSource> {
            network: TestNetwork<D::Options, NUM_NODES>,
            client: Client<ClientErr, SequencerApiVersion>,
            leaves: BoxStream<'static, Result<LeafQueryData<SeqTypes>, ClientErr>>,
            /// Every leaf read from `leaves`, indexed by height.
            decided: Vec<LeafQueryData<SeqTypes>>,
            _storage: Vec<D::Storage>,
        }

        impl<D: TestableSqlDataSource> Network<D> {
            /// A 0.7 network on a StakeTableV3 where every node holds an SLH-DSA secret, with
            /// the upgrade to the signing version open for proposals. `least_staked`, if any,
            /// is the node with the least stake.
            async fn start(least_staked: Option<usize>) -> anyhow::Result<Self> {
                let signing_upgrade = espresso_types::Upgrade {
                    mode: UpgradeMode::View(ViewBasedUpgrade {
                        start_voting_view: None,
                        stop_voting_view: None,
                        start_proposing_view: 0,
                        stop_proposing_view: u64::MAX,
                    }),
                    upgrade_type: UpgradeType::SlhDsa {},
                };
                let network_config = TestConfigBuilder::<NUM_NODES>::default()
                    .epoch_height(EPOCH_HEIGHT)
                    .epoch_start_block(0)
                    .slh_dsa_keys()
                    .upgrades(SLH_DSA_VERSION, [(SLH_DSA_VERSION, signing_upgrade)].into())
                    .build();

                let api_port = reserve_tcp_port().expect("No ports free for query service");
                let (storage, persistence) = node_storage::<D, NUM_NODES>().await;
                let config = TestNetworkConfigBuilder::<NUM_NODES, _, _>::with_num_nodes()
                    .api_config(D::options(&storage[0], Options::with_port(api_port)))
                    .persistences(persistence)
                    .network_config(network_config)
                    .pos_hook_with_registered(
                        DelegationConfig::VariableAmounts,
                        StakeTableContractVersion::V3,
                        UPGRADE,
                        &Self::by_ascending_stake(least_staked),
                    )
                    .await?
                    .build();
                let network = TestNetwork::new(config, UPGRADE).await;

                let client: Client<ClientErr, SequencerApiVersion> =
                    Client::new(format!("http://localhost:{api_port}").parse()?);
                client.connect(Some(Duration::from_secs(30))).await;
                let leaves = client
                    .socket("availability/stream/leaves/0")
                    .subscribe::<LeafQueryData<SeqTypes>>()
                    .await?
                    .boxed();
                Ok(Self {
                    network,
                    client,
                    leaves,
                    decided: Vec::new(),
                    _storage: storage,
                })
            }

            /// The nodes in the order of their registration, which `VariableAmounts` delegates
            /// 100, 200, .. 500 ESP to: the first holds a fifteenth of the stake, less than the
            /// tenth an upgrade can pass without.
            fn by_ascending_stake(least_staked: Option<usize>) -> Vec<usize> {
                let others = (0..NUM_NODES).filter(|node| Some(*node) != least_staked);
                least_staked.into_iter().chain(others).collect()
            }

            /// The first decided leaf that satisfies `found`, reading on until there is one.
            async fn first_decided(
                &mut self,
                what: &str,
                found: impl Fn(&LeafQueryData<SeqTypes>) -> bool,
            ) -> LeafQueryData<SeqTypes> {
                if let Some(leaf) = self.decided.iter().find(|leaf| found(leaf)) {
                    return leaf.clone();
                }
                let read_on = async {
                    loop {
                        let leaf = self.leaves.next().await.unwrap().unwrap();
                        tracing::info!(
                            height = leaf.height(),
                            view = ?leaf.leaf().view_number(),
                            version = %leaf.header().version(),
                            "waiting for {what}"
                        );
                        assert_eq!(leaf.height(), self.decided.len() as u64);
                        self.decided.push(leaf.clone());
                        if found(&leaf) {
                            break leaf;
                        }
                    }
                };
                timeout(TIMEOUT, read_on)
                    .await
                    .unwrap_or_else(|_| panic!("the network did not decide {what}"))
            }

            /// Upgrades the stake table contract to V4 and registers the SLH-DSA keys of the
            /// nodes at `registering` on it.
            async fn register_keys_on_l1(&mut self, registering: &[usize]) -> anyhow::Result<()> {
                let contracts = self.network.contracts.as_mut().expect("deployed contracts");
                upgrade_stake_table_to_v4(&self.network.cfg, contracts).await?;
                let stake_table = contracts.address(Contract::StakeTableProxy).unwrap();
                register_signing_keys(&self.network.cfg, stake_table, registering).await
            }

            /// With validator records but no SLH-DSA key on them, no upgrade certificate was
            /// carried or decided although the window has been open since the first view. What
            /// holds it back here is that leaders do not propose; that votes without a registered
            /// key do not count is tested in `hotshot-new-protocol` (`dual_upgrade.rs`).
            async fn assert_no_upgrade_without_keys(&self) {
                let validators = self.validators(FIRST_EPOCH_WITH_RECORDS).await;
                assert_eq!(validators.len(), NUM_NODES);
                for (account, validator) in &validators {
                    assert_eq!(validator.slh_dsa_key, None, "validator {account}");
                }
                for leaf in &self.decided {
                    let certificate = leaf.leaf().upgrade_certificate();
                    assert!(certificate.is_none(), "block {}", leaf.height());
                }
                for node in self.nodes() {
                    assert!(node.upgrade_lock().decided_upgrade_cert().is_none());
                }
            }

            /// The validators of the nodes at `registering` hold the stake an upgrade needs.
            async fn assert_stake_can_upgrade(&self, registering: &[usize]) {
                let validators = self.validators(FIRST_EPOCH_WITH_RECORDS).await;
                let registering = self.registered_keys(registering);
                let total: U256 = validators.values().map(|validator| validator.stake).sum();
                let able: U256 = validators
                    .iter()
                    .filter(|(account, _)| registering.contains_key(*account))
                    .map(|(_, validator)| validator.stake)
                    .sum();
                assert!(able >= upgrade_threshold(total), "{able} of {total}");
            }

            /// Headers are of 0.7 below `upgrade_height` and of the signing version from it on.
            fn assert_versions_change_at(&self, upgrade_height: u64) {
                for leaf in &self.decided[1..] {
                    let expected = if leaf.height() < upgrade_height {
                        UPGRADE.base
                    } else {
                        UPGRADE.target
                    };
                    assert_eq!(leaf.header().version(), expected, "block {}", leaf.height());
                }
            }

            /// Every node decided the upgrade on a certificate of votes signed with both keys,
            /// and each of its signers has its node's SLH-DSA key on its validator record in the
            /// epoch of the votes. A node outside `registering` is not a signer.
            async fn assert_upgraded_on_dual_votes(&self, registering: &[usize]) {
                // The first decided carrier decides the upgrade: nodes let the earliest one win,
                // and reject a proposal that carries a certificate past its `decide_by`.
                let carrier = self
                    .decided
                    .iter()
                    .find(|leaf| leaf.leaf().upgrade_certificate().is_some())
                    .expect("a decided leaf carries the upgrade certificate");
                let certificate = carrier.leaf().upgrade_certificate().unwrap();
                assert_eq!(certificate.data.old_version, UPGRADE.base);
                assert_eq!(certificate.data.new_version, UPGRADE.target);
                let Some(ConsensusQc::Dual(..)) = &certificate.signatures else {
                    panic!("the upgrade certificate is not dual: {certificate:?}");
                };
                for (i, node) in self.nodes().enumerate() {
                    let decided = node.upgrade_lock().decided_upgrade_cert();
                    assert_eq!(decided.as_ref(), Some(certificate), "node {i}");
                }

                // An upgrade certificate is carried in the epoch of its votes.
                let epoch = epoch_of(carrier);
                let stake_table = self.stake_table(epoch).await;
                let validators = self.validators(epoch).await;
                let signers = certificate.signatures.as_ref().unwrap().signer_bits();
                assert_eq!(signers.len(), stake_table.len());
                let registered = self.registered_keys(registering);
                for signer in signers.iter_ones() {
                    let key = stake_table[signer].stake_table_entry.stake_key;
                    let (account, validator) = validators
                        .iter()
                        .find(|(_, validator)| validator.consensus_key(SchemeId::Bls) == Some(key))
                        .expect("a signer is a validator");
                    let on_record = validator.consensus_key(SchemeId::SlhDsa);
                    assert!(on_record.is_some(), "signer {account} has no SLH-DSA key");
                    assert_eq!(on_record, registered.get(account).copied(), "{account}");
                }
                tracing::info!(
                    epoch,
                    signers = signers.count_ones(),
                    "upgraded on dual votes"
                );
            }

            /// The committee before `signing_epoch` is named by BLS keys. That of
            /// `signing_epoch`, the first selected at a root of the signing version, is the
            /// nodes at `registering`, named by the SLH-DSA keys they registered on L1.
            async fn assert_committee_keys_change_at(
                &self,
                signing_epoch: u64,
                registering: &[usize],
            ) {
                let before = self.stake_table(signing_epoch - 1).await;
                assert_eq!(before.len(), NUM_NODES);
                for member in &before {
                    assert_eq!(member.stake_table_entry.stake_key.scheme(), SchemeId::Bls);
                }

                let members: HashSet<PubKey> = self
                    .stake_table(signing_epoch)
                    .await
                    .iter()
                    .map(|member| member.stake_table_entry.stake_key)
                    .collect();
                let registered: HashSet<PubKey> =
                    self.registered_keys(registering).into_values().collect();
                assert_eq!(members, registered);
                assert!(members.iter().all(|key| key.scheme() == SchemeId::SlhDsa));
            }

            /// Certificates are of the scheme of their block's epoch, BLS below `signing_epoch`
            /// and SLH-DSA from it on: the QC of every leaf and the cert2 that ends each epoch.
            async fn assert_certificates_change_at(&self, signing_epoch: u64) {
                for leaf in &self.decided[1..] {
                    let expected = if epoch_of(leaf) < signing_epoch {
                        SchemeId::Bls
                    } else {
                        SchemeId::SlhDsa
                    };
                    let height = leaf.height();
                    assert_eq!(scheme_of(&leaf.qc().signatures), expected, "block {height}");
                }
                for epoch in 1..=signing_epoch {
                    let expected = if epoch < signing_epoch {
                        SchemeId::Bls
                    } else {
                        SchemeId::SlhDsa
                    };
                    let height = epoch * EPOCH_HEIGHT;
                    let cert2 = self
                        .client
                        .get::<Certificate2<SeqTypes>>(&format!("availability/cert2/{height}"))
                        .send()
                        .await
                        .expect("the cert2 of a decided block");
                    assert_eq!(scheme_of(&cert2.signatures), expected, "block {height}");
                }
            }

            /// The SLH-DSA key of each node at `nodes`, by the account of its validator.
            fn registered_keys(&self, nodes: &[usize]) -> HashMap<Address, PubKey> {
                let cfg = &self.network.cfg;
                let accounts = cfg.staking_priv_keys();
                nodes
                    .iter()
                    .map(|&i| {
                        let secret = cfg.slh_dsa_key(i).expect("node holds an SLH-DSA secret");
                        let account = accounts[i].signer.address();
                        (account, PubKey::SlhDsa(secret.public_key()))
                    })
                    .collect()
            }

            async fn validators(&self, epoch: u64) -> AuthenticatedValidatorMap {
                self.client
                    .get(&format!("node/validators/{epoch}"))
                    .send()
                    .await
                    .expect("the validators of a decided epoch")
            }

            async fn stake_table(&self, epoch: u64) -> Vec<PeerConfig<SeqTypes>> {
                self.client
                    .get(&format!("node/stake-table/{epoch}"))
                    .send()
                    .await
                    .expect("the stake table of a decided epoch")
            }

            fn nodes(
                &self,
            ) -> impl Iterator<Item = &SequencerContext<<D::Options as PersistenceOptions>::Persistence>>
            {
                (0..NUM_NODES).map(|i| self.network.node(i))
            }
        }

        fn is_signing_version(leaf: &LeafQueryData<SeqTypes>) -> bool {
            leaf.header().version() >= SLH_DSA_VERSION
        }

        fn epoch_of(leaf: &LeafQueryData<SeqTypes>) -> u64 {
            epoch_from_block_number(leaf.height(), EPOCH_HEIGHT)
        }

        fn scheme_of(signatures: &Option<ConsensusQc>) -> SchemeId {
            match signatures {
                Some(ConsensusQc::Bls(..)) => SchemeId::Bls,
                Some(ConsensusQc::SlhDsa(_)) => SchemeId::SlhDsa,
                other => panic!("neither a BLS nor an SLH-DSA certificate: {other:?}"),
            }
        }
    }

    /// Full-application epoch-boundary committee change: a validator sends a
    /// real `deregisterValidator` transaction to the StakeTable contract on
    /// L1 mid-run, drops out of the consensus committee at the epoch boundary
    /// where the exit activates, and the reduced committee keeps deciding.
    ///
    /// Runs genesis at `NEW_PROTOCOL_VERSION` (StakeTable V3), so this covers
    /// the whole pipeline the HotShot-level tests in
    /// `hotshot-new-protocol/src/tests/stake_table_changes.rs` mock out:
    /// L1 event fetching, `select_active_validator_set`, and epoch-root-driven
    /// membership updates.
    #[apply(sql_data_sources)]
    async fn test_new_protocol_validator_exit_at_epoch_boundary<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        const NUM_NODES: usize = 5;
        const EPOCH_HEIGHT: u64 = 10;
        /// How many epochs after the exit transaction we allow for the event
        /// to finalize on L1 and reach a stake table snapshot before failing.
        const MAX_ACTIVATION_EPOCHS: u64 = 10;

        let network_config = TestConfigBuilder::default()
            .epoch_height(EPOCH_HEIGHT)
            .epoch_start_block(0)
            .build();

        let api_port = reserve_tcp_port().expect("No ports free for query service");

        let (storage, persistence) = node_storage::<D, NUM_NODES>().await;

        let config = TestNetworkConfigBuilder::<NUM_NODES, _, _>::with_num_nodes()
            .api_config(D::options(&storage[0], Options::with_port(api_port)))
            .network_config(network_config.clone())
            .persistences(persistence)
            .build();

        let network = TestNetwork::new(config, TEST_UPGRADE).await;
        let st_addr = network
            .contracts
            .as_ref()
            .unwrap()
            .address(Contract::StakeTableProxy)
            .unwrap();

        // Exit the last node's validator. The node keeps running (matching
        // the HotShot-level leave test), but must disappear from the
        // committee. Node 0 serves the query API, so it stays a member.
        let (exiting, exiting_provider) = network_config
            .validator_providers()
            .pop()
            .expect("at least one validator");

        let client: Client<ClientErr, SequencerApiVersion> =
            Client::new(format!("http://localhost:{api_port}").parse().unwrap());
        client.connect(Some(Duration::from_secs(30))).await;

        // Let the network settle into normal epoch operation before exiting.
        let mut events = network.peers[0].event_stream();
        wait_for_epochs(&mut events, EPOCH_HEIGHT, 3).await;
        let exit_epoch = network.peers[0]
            .decided_leaf()
            .await
            .epoch(EPOCH_HEIGHT)
            .unwrap()
            .u64();

        let validators = client
            .get::<AuthenticatedValidatorMap>(&format!("node/validators/{exit_epoch}"))
            .send()
            .await
            .expect("validators for the exit epoch");
        assert!(
            validators.contains_key(&exiting),
            "exiting validator should be in the committee before its exit activates"
        );
        assert_eq!(validators.len(), NUM_NODES);

        let receipt = StakingTransaction::DeregisterValidator {
            stake_table: st_addr,
        }
        .send(&exiting_provider)
        .await?
        .get_receipt()
        .await?;
        assert!(receipt.status(), "deregistration transaction reverted");

        // The exit activates at the first epoch whose stake table snapshot is
        // taken after the event finalizes on L1; scan forward until it does.
        let mut activation_epoch = None;
        for epoch in exit_epoch + 1..=exit_epoch + MAX_ACTIVATION_EPOCHS {
            wait_for_epochs(&mut events, EPOCH_HEIGHT, epoch).await;
            let validators = client
                .get::<AuthenticatedValidatorMap>(&format!("node/validators/{epoch}"))
                .send()
                .await
                .expect("validators for a decided epoch");
            if !validators.contains_key(&exiting) {
                assert_eq!(
                    validators.len(),
                    NUM_NODES - 1,
                    "only the exited validator should have left the committee"
                );
                activation_epoch = Some(epoch);
                break;
            }
            assert_eq!(validators.len(), NUM_NODES);
        }
        let activation_epoch = activation_epoch.unwrap_or_else(|| {
            panic!("validator still in the committee {MAX_ACTIVATION_EPOCHS} epochs after exiting")
        });

        // The reduced committee must keep deciding across further epoch
        // boundaries.
        wait_for_epochs(&mut events, EPOCH_HEIGHT, activation_epoch + 2).await;

        Ok(())
    }

    const FOLLOW_TIMEOUT: Duration = Duration::from_secs(240);

    /// Node 0 is the follower's only upstream. The query service only stores new heights through
    /// the follow loop, so the follower's archive reaching the validators' tip proves it follows
    /// live; then the endpoints a staked query node serves are compared with node 0's.
    #[apply(sql_data_sources)]
    async fn test_light_client_follower_query_node<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        const NUM_NODES: usize = 5;
        const EPOCH_HEIGHT: u64 = 10;
        const EPOCHS_TO_FOLLOW: u64 = 12;
        /// Inside epoch 10, which starts at height 91. The seed installs epochs 7 to 11.
        const LC_CONTRACT_HEIGHT: u64 = 92;
        const EPOCHS_BEFORE_START: u64 = 10;
        /// The backfilled epoch whose block reward reads the root below its own.
        const BACKFILLED_EPOCH_WITH_PRECEDING_ROOT: u64 = 6;
        const NEW_PROTOCOL: Upgrade = Upgrade::trivial(NEW_PROTOCOL_VERSION);

        let network_config = TestConfigBuilder::default()
            .epoch_height(EPOCH_HEIGHT)
            .epoch_start_block(0)
            .build();

        let api_port = reserve_tcp_port().expect("No ports free for query service");
        let api_url: Url = format!("http://localhost:{api_port}").parse()?;

        let storage = join_all((0..NUM_NODES).map(|_| D::create_storage())).await;
        let persistence: [_; NUM_NODES] = storage
            .iter()
            .map(<D as TestableSequencerDataSource>::persistence_options)
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        let follower_storage = D::create_storage().await;

        let config = TestNetworkConfigBuilder::<NUM_NODES, _, _>::with_num_nodes()
            .api_config(
                Options::with_port(api_port)
                    .catchup(Default::default())
                    .config(Default::default())
                    .submit(Default::default())
                    .query_sql(Query::default(), D::tmp_options(&storage[0])),
            )
            .network_config(network_config)
            .persistences(persistence)
            .catchups(std::array::from_fn(|_| {
                StatePeers::<SequencerApiVersion>::from_urls(
                    vec![api_url.clone()],
                    Default::default(),
                    Duration::from_secs(2),
                    &NoMetrics,
                )
            }))
            .pos_hook(
                DelegationConfig::MultipleDelegators,
                StakeTableContractVersion::V3,
                NEW_PROTOCOL,
            )
            .await?
            .build();

        let genesis_state = config.states()[0].clone();
        let network = TestNetwork::new(config, NEW_PROTOCOL).await;
        let api_client: Client<ClientErr, SequencerApiVersion> = Client::new(api_url.clone());
        assert!(
            api_client.connect(Some(Duration::from_secs(60))).await,
            "node 0 query API did not come up"
        );

        // The mock LC contract is finalized in epoch 10 while the follower holds only the genesis pair.
        let mut events = network.server.event_stream();
        wait_for_epochs(&mut events, EPOCH_HEIGHT, EPOCHS_BEFORE_START).await;
        let lc_contract_header: Header = api_client
            .get(&format!("availability/header/{LC_CONTRACT_HEIGHT}"))
            .send()
            .await?;
        network
            .cfg
            .set_lc_contract_finalized_state(
                network
                    .contracts
                    .as_ref()
                    .expect("the network deploys contracts"),
                &lc_contract_header,
                &lc_contract_header,
            )
            .await?;

        let genesis = follower_genesis(&network.cfg, &genesis_state, NEW_PROTOCOL);
        let params = FollowerParams {
            upstreams: vec![api_url.clone()],
            config_peers: None,
            catchup: CatchupParams {
                state_peers: vec![api_url.clone()],
                backoff: Default::default(),
                base_timeout: Duration::from_secs(2),
                local_timeout: Duration::from_secs(5),
                http_delay: Duration::ZERO,
            },
            bootstrap_epoch_catchup_timeout: Duration::from_secs(30),
            options: FollowerOptions {
                poll_interval: Duration::from_millis(500),
                max_blocks_per_poll: 10,
                light_client: Default::default(),
                light_client_db: Default::default(),
                light_client_genesis: None,
            },
        };
        let l1_params = || L1Params {
            urls: vec![network.cfg.l1_url()],
            options: network.cfg.l1_opt(),
        };
        let follower_port = reserve_tcp_port().expect("No ports free for query service");
        let (mut follower, follower_client) = start_follower::<D>(
            &follower_storage,
            follower_port,
            genesis.clone(),
            params.clone(),
            l1_params(),
        )
        .await?;

        let init_export = reqwest::get(format!(
            "http://localhost:{follower_port}/v1/status/metrics"
        ))
        .await?
        .text()
        .await?;
        // `start_follower` returns after init, so the seed ran at init, not in a later poll.
        assert!(
            metric_value(&init_export, "consensus_catchup_lc_contract_seeds") >= Some(1.0),
            "{init_export}"
        );

        wait_for_epochs(&mut events, EPOCH_HEIGHT, EPOCHS_TO_FOLLOW).await;
        let tip = network.server.decided_leaf().await.height();
        assert_follows_to(&follower, &follower_client, tip).await?;

        let export = reqwest::get(format!(
            "http://localhost:{follower_port}/v1/status/metrics"
        ))
        .await?
        .text()
        .await?;
        assert!(
            metric_value(&export, "light_client_follower_block_height") > Some(tip as f64),
            "{export}"
        );
        assert!(
            metric_value(&export, "light_client_latest_stake_table_epoch")
                >= Some(epoch_from_block_number(tip, EPOCH_HEIGHT) as f64),
            "{export}"
        );
        assert_eq!(
            metric_value(&export, "light_client_verification_failures"),
            Some(0.0),
            "{export}"
        );

        // The seed skipped the epochs below its window; the backfill stores them.
        timeout(Duration::from_secs(60), async {
            loop {
                let export = reqwest::get(format!(
                    "http://localhost:{follower_port}/v1/status/metrics"
                ))
                .await?
                .text()
                .await?;
                if metric_value(&export, "consensus_catchup_stake_table_backfill_stored")
                    >= Some(4.0)
                    && metric_value(
                        &export,
                        "consensus_catchup_stake_table_backfill_missing_epochs",
                    ) == Some(0.0)
                {
                    return anyhow::Ok(());
                }
                sleep(Duration::from_millis(500)).await;
            }
        })
        .await
        .context("the stake table backfill did not store the skipped epochs")??;
        assert_same_stored_stake(
            &*network.server.persistence(),
            &*follower.handle().membership(),
            EpochNumber::new(BACKFILLED_EPOCH_WITH_PRECEDING_ROOT),
        )
        .await?;

        let finalized_height = latest_cert2_height(&api_client, tip)
            .await
            .context("no cert2 stored on a new protocol chain")?;
        assert_same_chain(&api_client, &follower_client, finalized_height).await?;
        assert_same_epoch_state(
            &api_client,
            &follower_client,
            epoch_from_block_number(tip, EPOCH_HEIGHT),
        )
        .await?;
        assert_same_merklized_state(
            &api_client,
            &follower_client,
            finalized_height,
            TestConfig::<NUM_NODES>::builder_key().fee_account(),
            genesis_state.chain_config.commit(),
        )
        .await?;
        let rewarded: Vec<RewardAccountV2> = network
            .server
            .decided_state()
            .await
            .unwrap()
            .reward_merkle_tree_v2
            .iter()
            .map(|(account, _)| *account)
            .collect();
        assert!(
            !rewarded.is_empty(),
            "no rewards distributed after {EPOCHS_TO_FOLLOW} epochs"
        );
        assert_same_rewards(&api_client, &follower_client, tip, &rewarded).await?;

        let txn = Transaction::new(NamespaceId::from(1_u32), vec![1, 2, 3]);
        let hash: Commitment<Transaction> = follower_client
            .post("submit/submit")
            .body_binary(&txn)?
            .send()
            .await
            .context("follower did not forward the transaction")?;
        assert_eq!(hash, txn.commit());
        wait_for_decide_on_handle(&mut events, &txn).await;

        assert_same_response(&api_client, &follower_client, "config/hotshot").await?;
        follower_client
            .get::<LeafProof>(&format!("light-client/leaf/{finalized_height}"))
            .send()
            .await
            .context("follower does not serve light client proofs")?;
        assert_validator_only_routes_not_found(&follower_client, finalized_height).await;

        // Only one node may write to the database, so the first follower stops before the second
        // starts.
        follower.shut_down().await;
        drop(follower);
        let (_follower, follower_client) = start_follower::<D>(
            &follower_storage,
            reserve_tcp_port().expect("No ports free for query service"),
            genesis,
            params,
            l1_params(),
        )
        .await?;
        wait_for_epochs(&mut events, EPOCH_HEIGHT, EPOCHS_TO_FOLLOW + 1).await;
        let tip = network.server.decided_leaf().await.height();
        timeout(
            FOLLOW_TIMEOUT,
            wait_until_block_height(&follower_client, "node/block-height", tip + 1),
        )
        .await
        .context("restarted follower did not catch up with the validators")?;

        Ok(())
    }

    /// Mirrors what `TestConfig::init_node` gives its validators.
    fn follower_genesis<const N: usize>(
        cfg: &TestConfig<N>,
        genesis_state: &ValidatedState,
        upgrade: Upgrade,
    ) -> NodeGenesis {
        let hotshot = cfg.hotshot_config();
        let chain_config = genesis_state
            .chain_config
            .resolve()
            .expect("test states carry a full chain config");
        NodeGenesis {
            base_version: upgrade.base,
            upgrade_version: upgrade.target,
            genesis_version: upgrade.base,
            epoch_height: Some(hotshot.epoch_height),
            drb_difficulty: Some(hotshot.drb_difficulty),
            drb_upgrade_difficulty: Some(hotshot.drb_upgrade_difficulty),
            epoch_start_block: Some(hotshot.epoch_start_block),
            stake_table_capacity: Some(hotshot.stake_table_capacity),
            chain_config,
            stake_table: StakeTableConfig {
                capacity: hotshot.stake_table_capacity,
            },
            accounts: [(
                TestConfig::<N>::builder_key().fee_account(),
                U256::MAX.into(),
            )]
            .into_iter()
            .collect(),
            l1_finalized: L1Finalized::Number { number: 0 },
            header: GenesisHeader {
                chain_config,
                ..Default::default()
            },
            upgrades: cfg.upgrades(),
            da_committees: None,
        }
    }

    /// The value of `series`, a metric name with its labels if any, in a `status/metrics` export.
    fn metric_value(export: &str, series: &str) -> Option<f64> {
        export
            .lines()
            .find_map(|line| line.strip_prefix(series)?.strip_prefix(' ')?.parse().ok())
    }

    async fn start_follower<D: TestableSqlDataSource>(
        storage: &<D as TestableSequencerDataSource>::Storage,
        port: u16,
        genesis: NodeGenesis,
        params: FollowerParams,
        l1_params: L1Params,
    ) -> anyhow::Result<(
        FollowerContext<<D::Options as PersistenceOptions>::Persistence>,
        Client<ClientErr, SequencerApiVersion>,
    )> {
        let mut db = D::persistence_options(storage);
        let persistence = db.create().await?;
        let handle = db
            .enable_query_module(
                Options::with_port(port),
                Query {
                    peers: params.upstreams.clone(),
                    ..Default::default()
                },
            )
            .catchup(Default::default())
            .config(Default::default())
            .submit(Default::default())
            .serve(move |metrics, sink, _, registry| {
                async move {
                    init_follower_node(
                        genesis,
                        params,
                        metrics,
                        LightClientMetrics::new(&*registry),
                        persistence,
                        l1_params,
                        sink,
                    )
                    .await
                }
                .boxed()
            })
            .await
            .context("follower should start")?;
        let follower = FollowerContext::new(handle);

        let client: Client<ClientErr, SequencerApiVersion> =
            Client::new(format!("http://localhost:{port}").parse()?);
        ensure!(
            client.connect(Some(Duration::from_secs(60))).await,
            "follower query API did not come up"
        );
        Ok((follower, client))
    }

    async fn assert_follows_to<P: SequencerPersistence>(
        follower: &FollowerContext<P>,
        follower_client: &Client<ClientErr, SequencerApiVersion>,
        tip: u64,
    ) -> anyhow::Result<()> {
        timeout(FOLLOW_TIMEOUT, async {
            while follower.decided_leaf().await.height() < tip {
                sleep(Duration::from_secs(1)).await;
            }
        })
        .await
        .context("follower did not decide up to the validators' tip")?;
        // `node/block-height` counts blocks, so `tip` is stored at `tip + 1`.
        timeout(
            FOLLOW_TIMEOUT,
            wait_until_block_height(follower_client, "node/block-height", tip + 1),
        )
        .await
        .context("follower's archive did not reach the validators' tip")
    }

    /// Cert2s are only stored at the heights they finalize.
    async fn latest_cert2_height(
        client: &Client<ClientErr, SequencerApiVersion>,
        tip: u64,
    ) -> Option<u64> {
        for height in (1..tip).rev() {
            if client
                .get::<Certificate2<SeqTypes>>(&format!("availability/cert2/{height}"))
                .send()
                .await
                .is_ok()
            {
                return Some(height);
            }
        }
        None
    }

    async fn assert_same_chain(
        api_client: &Client<ClientErr, SequencerApiVersion>,
        follower_client: &Client<ClientErr, SequencerApiVersion>,
        height: u64,
    ) -> anyhow::Result<()> {
        for path in [
            format!("availability/leaf/{height}"),
            format!("availability/header/{height}"),
            format!("availability/block/{height}"),
            format!("availability/vid/common/{height}"),
            format!("availability/cert2/{height}"),
            format!("catchup/{height}/cert2"),
        ] {
            assert_same_response(api_client, follower_client, &path).await?;
        }
        Ok(())
    }

    async fn assert_same_epoch_state(
        api_client: &Client<ClientErr, SequencerApiVersion>,
        follower_client: &Client<ClientErr, SequencerApiVersion>,
        current_epoch: u64,
    ) -> anyhow::Result<()> {
        for epoch in 1..=current_epoch {
            for path in [
                format!("node/stake-table/{epoch}"),
                format!("node/validators/{epoch}"),
                format!("node/block-reward/epoch/{epoch}"),
            ] {
                assert_same_response(api_client, follower_client, &path).await?;
            }
            let state_cert = format!("availability/state-cert-v2/{epoch}");
            if api_client
                .get::<serde_json::Value>(&state_cert)
                .send()
                .await
                .is_ok()
            {
                assert_same_response(api_client, follower_client, &state_cert).await?;
            }
        }
        Ok(())
    }

    /// The stored stake table of `epoch`, with its block reward and hash, is the same in both
    /// storages.
    async fn assert_same_stored_stake(
        validator: &dyn MembershipPersistence,
        follower: &dyn MembershipPersistence,
        epoch: EpochNumber,
    ) -> anyhow::Result<()> {
        let expected = validator
            .load_stake(epoch)
            .await?
            .with_context(|| format!("node 0 stores no stake table for epoch {epoch}"))?;
        let actual = follower
            .load_stake(epoch)
            .await?
            .with_context(|| format!("follower stores no stake table for epoch {epoch}"))?;
        ensure!(
            expected.1.is_some(),
            "node 0 stores no block reward for epoch {epoch}"
        );
        ensure!(
            actual == expected,
            "epoch {epoch}: follower stored {actual:?}, node 0 stored {expected:?}"
        );
        Ok(())
    }

    async fn assert_same_merklized_state(
        api_client: &Client<ClientErr, SequencerApiVersion>,
        follower_client: &Client<ClientErr, SequencerApiVersion>,
        height: u64,
        account: FeeAccount,
        chain_config: Commitment<ChainConfig>,
    ) -> anyhow::Result<()> {
        for client in [api_client, follower_client] {
            timeout(
                FOLLOW_TIMEOUT,
                wait_until_block_height(client, "fee-state/block-height", height + 1),
            )
            .await
            .context("merklized state did not reach the finalized height")?;
        }
        let leaf: LeafQueryData<SeqTypes> = api_client
            .get(&format!("availability/leaf/{height}"))
            .send()
            .await?;
        let view = leaf.leaf().view_number();
        for path in [
            format!("fee-state/{height}/{account}"),
            format!("catchup/{height}/{view}/account/{account}"),
            format!("catchup/{height}/{view}/blocks"),
            format!("catchup/chain-config/{chain_config}"),
        ] {
            assert_same_response(api_client, follower_client, &path).await?;
        }
        Ok(())
    }

    async fn assert_same_rewards(
        api_client: &Client<ClientErr, SequencerApiVersion>,
        follower_client: &Client<ClientErr, SequencerApiVersion>,
        tip: u64,
        accounts: &[RewardAccountV2],
    ) -> anyhow::Result<()> {
        for client in [api_client, follower_client] {
            timeout(
                FOLLOW_TIMEOUT,
                wait_until_block_height(client, "reward-state-v2/block-height", tip + 1),
            )
            .await
            .context("reward state did not reach the tip")?;
        }
        for account in accounts {
            assert_same_response(
                api_client,
                follower_client,
                &format!("reward-state-v2/reward-claim-input/{tip}/{account}"),
            )
            .await?;
        }
        Ok(())
    }

    async fn assert_validator_only_routes_not_found(
        follower_client: &Client<ClientErr, SequencerApiVersion>,
        height: u64,
    ) {
        for path in [
            format!("state-signature/block/{height}"),
            "status/keys".to_string(),
        ] {
            let err = follower_client
                .get::<serde_json::Value>(&path)
                .send()
                .await
                .unwrap_err();
            assert_matches!(err, ClientErr { status, .. } if status == StatusCode::NOT_FOUND, "{path}");
        }
    }

    /// A path both nodes fail on proves nothing about the follower, so node 0 has to succeed.
    async fn assert_same_response(
        expected: &Client<ClientErr, SequencerApiVersion>,
        actual: &Client<ClientErr, SequencerApiVersion>,
        path: &str,
    ) -> anyhow::Result<()> {
        let expected: serde_json::Value = expected
            .get(path)
            .send()
            .await
            .with_context(|| format!("{path}: node 0 did not answer"))?;
        let actual = actual
            .get::<serde_json::Value>(path)
            .send()
            .await
            .map_err(|err| err.status);
        ensure!(
            actual.as_ref() == Ok(&expected),
            "{path}: follower answered {actual:?}, node 0 answered {expected:?}"
        );
        Ok(())
    }

    /// A query node whose database is wiped has to rebuild itself from its peer
    /// and rejoin consensus.
    ///
    /// Six nodes run the new protocol from genesis. Nodes 0 and 1 both serve the
    /// query API and are peered at each other so either can backfill from the
    /// other; nodes 2 through 5 are plain validators. Once the network decides
    /// past epoch seven, node 1 is taken down and started again on an empty
    /// database: no consensus state, no archive, no merklized state. To recover
    /// it has to bootstrap its stake-table window, resync consensus, backfill
    /// the chain it lost from node 0 (including the new protocol's cert2
    /// finality certificates), and resume proposing.
    #[apply(sql_data_sources)]
    async fn test_new_protocol_query_node_restart_with_fresh_storage<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        const NUM_NODES: usize = 6;
        const EPOCH_HEIGHT: u64 = 10;
        const EPOCHS_BEFORE_RESTART: u64 = 7;
        const TEST_UPGRADE: Upgrade = Upgrade::trivial(NEW_PROTOCOL_VERSION);
        /// Bound on each stage of the restarted node's recovery.
        const RECOVERY_TIMEOUT: Duration = Duration::from_secs(240);

        let network_config = TestConfigBuilder::default()
            .epoch_height(EPOCH_HEIGHT)
            .epoch_start_block(0)
            .build();

        let api_port = reserve_tcp_port().expect("No ports free for query service");
        let query_port = reserve_tcp_port().expect("No ports free for query service");
        let api_url: Url = format!("http://localhost:{api_port}").parse()?;
        let query_url: Url = format!("http://localhost:{query_port}").parse()?;

        let (storage, persistence) = node_storage::<D, NUM_NODES>().await;

        // Both query nodes need the catchup and light client modules: state
        // catchup is served over the former, and the query service validates
        // leaves fetched from a peer with light client proofs served over the
        // latter. Every node can catch up from either query node.
        let query_urls = vec![api_url.clone(), query_url.clone()];
        let config = TestNetworkConfigBuilder::<NUM_NODES, _, _>::with_num_nodes()
            .api_config(
                Options::with_port(api_port)
                    .catchup(Default::default())
                    .query_sql(
                        Query {
                            peers: vec![query_url.clone()],
                            ..Default::default()
                        },
                        D::tmp_options(&storage[0]),
                    ),
            )
            .network_config(network_config)
            .persistences(persistence.clone())
            .catchups(std::array::from_fn(|_| {
                StatePeers::<SequencerApiVersion>::from_urls(
                    query_urls.clone(),
                    Default::default(),
                    Duration::from_secs(2),
                    &NoMetrics,
                )
            }))
            .build();
        let mut network = TestNetwork::new(config, TEST_UPGRADE).await;
        let genesis_state = network.genesis_state(0);

        // `TestNetwork` only gives node 0 an API, so node 1 has to be served
        // separately to become the second query node. Its keys are already in the
        // config, so it rejoins under the same index.
        network.peers[0].shut_down().await;
        network.peers.remove(0);

        let cfg = network.cfg.clone();
        let peer_url = api_url.clone();
        let start_query_node = move |db: persistence::sql::Options| {
            serve_query_node(
                cfg.clone(),
                genesis_state.clone(),
                D::sql_persistence_options(db.clone()),
                db,
                Options::with_port(query_port).catchup(Default::default()),
                vec![peer_url.clone()],
                peer_url.clone(),
            )
        };

        let mut query_node = start_query_node(D::tmp_options(&storage[1])).await;

        let api_client: Client<ClientErr, SequencerApiVersion> = Client::new(api_url);
        let query_client: Client<ClientErr, SequencerApiVersion> = Client::new(query_url);
        assert!(
            api_client.connect(Some(Duration::from_secs(60))).await,
            "node 0 query API did not come up"
        );
        assert!(
            query_client.connect(Some(Duration::from_secs(60))).await,
            "node 1 query API did not come up"
        );

        // Run the network for seven epochs, watching a validator that stays up
        // for the whole test.
        let mut events = network.peers[0].event_stream();
        wait_for_epochs(&mut events, EPOCH_HEIGHT, EPOCHS_BEFORE_RESTART).await;

        // The node about to be wiped must be healthy first, otherwise the test
        // would prove nothing about recovering from a wipe.
        let height_before_restart = query_node.decided_leaf().await.height();
        timeout(
            RECOVERY_TIMEOUT,
            wait_until_block_height(
                &query_client,
                "block-state/block-height",
                height_before_restart,
            ),
        )
        .await
        .context("second query node was not caught up before the restart")?;

        // Pick a height the new protocol finalized with a cert2 to check the
        // restarted node backfills those too. A cert2 is only stored at the
        // height it finalizes, so scan back from the tip for one.
        let mut finalized_height = None;
        for height in (1..height_before_restart).rev() {
            if api_client
                .get::<espresso_types::Certificate2<SeqTypes>>(&format!(
                    "availability/cert2/{height}"
                ))
                .send()
                .await
                .is_ok()
            {
                finalized_height = Some(height);
                break;
            }
        }
        let finalized_height =
            finalized_height.context("no cert2 stored on a new protocol chain")?;

        tracing::info!(
            height_before_restart,
            finalized_height,
            "restarting the second query node with fresh storage"
        );
        query_node.shut_down().await;
        // The node has to come back on the same ports: node 0 dials the query
        // API at the peer URL baked in at network construction, and cliquenet
        // peers dial the address registered in the stake table. `shut_down`
        // aborts the server tasks without waiting for them to finish, so poll
        // until the old listeners are actually gone before rebinding.
        let cliquenet_port = network.cfg.known_nodes_with_stake()[1]
            .connect_info
            .as_ref()
            .expect("node 1 registered cliquenet connect info")
            .p2p_addr
            .port();
        timeout(RECOVERY_TIMEOUT, async {
            for port in [query_port, cliquenet_port] {
                while std::net::TcpListener::bind(("127.0.0.1", port)).is_err() {
                    sleep(Duration::from_millis(100)).await;
                }
            }
        })
        .await
        .context("shut-down node did not release its ports")?;

        let fresh_storage = D::create_storage().await;
        let query_node = start_query_node(D::tmp_options(&fresh_storage)).await;
        assert!(
            query_client.connect(Some(Duration::from_secs(60))).await,
            "restarted query API did not come up"
        );

        // First it has to get back to the height it lost, in both the archive and
        // the merklized state derived from it.
        timeout(
            RECOVERY_TIMEOUT,
            wait_until_block_height(&query_client, "status/block-height", height_before_restart),
        )
        .await
        .context("restarted node did not rebuild its archive")?;
        timeout(
            RECOVERY_TIMEOUT,
            wait_until_block_height(
                &query_client,
                "block-state/block-height",
                height_before_restart,
            ),
        )
        .await
        .context("restarted node did not rebuild its merklized state")?;

        // Reaching the tip only proves it is following consensus again, so stream
        // the whole range it lost from both nodes: the restarted node's copy can
        // only have come from node 0, and it has to be the chain the network
        // actually decided. Streaming also forces the restarted node to backfill
        // every leaf in the range, since the stream endpoint fetches on demand.
        let wiped_range = (height_before_restart - 1) as usize;
        let stream_leaves = |client: Client<ClientErr, SequencerApiVersion>, who: &'static str| async move {
            let leaves: Vec<LeafQueryData<SeqTypes>> = client
                .socket("availability/stream/leaves/1")
                .subscribe()
                .await
                .with_context(|| format!("subscribing to {who}'s leaf stream"))?
                .take(wiped_range)
                .try_collect()
                .await
                .with_context(|| format!("{who}'s leaf stream errored"))?;
            anyhow::Ok(leaves)
        };
        // Node 0's stream returns immediately, so the shared timeout is in
        // practice a bound on the restarted node's backfill.
        let (ours, theirs) = timeout(
            RECOVERY_TIMEOUT,
            future::try_join(
                stream_leaves(query_client.clone(), "the restarted node"),
                stream_leaves(api_client.clone(), "node 0"),
            ),
        )
        .await
        .context("streaming the wiped range stalled")??;
        assert_eq!(
            ours.len(),
            wiped_range,
            "restarted node's leaf stream ended early"
        );
        assert_eq!(
            theirs.len(),
            wiped_range,
            "node 0's leaf stream ended early"
        );
        for (ours, theirs) in ours.iter().zip(&theirs) {
            assert_eq!(
                ours.hash(),
                theirs.hash(),
                "restarted node's leaf at height {} diverges from node 0",
                ours.height(),
            );
            assert_eq!(
                ours.header().version(),
                NEW_PROTOCOL_VERSION,
                "block {} should have been produced under the new protocol",
                ours.height(),
            );
        }

        let cert2 = timeout(RECOVERY_TIMEOUT, async {
            loop {
                match query_client
                    .get::<espresso_types::Certificate2<SeqTypes>>(&format!(
                        "availability/cert2/{finalized_height}"
                    ))
                    .send()
                    .await
                {
                    Ok(cert2) => break cert2,
                    Err(err) => {
                        tracing::info!(finalized_height, %err, "cert2 not backfilled yet")
                    },
                }
                sleep(Duration::from_secs(2)).await;
            }
        })
        .await
        .context("restarted node did not backfill the cert2")?;
        assert_eq!(cert2.data.block_number, finalized_height);

        // Tracking decides is not enough to call the node a participant: wait for
        // a block it proposed itself to be decided after the restart.
        let node_1_key = network.cfg.known_nodes_with_stake()[1]
            .stake_table_entry
            .stake_key;
        let coordinator = query_node.node_state().coordinator;
        let mut events = query_node.event_stream();
        let proposed = timeout(RECOVERY_TIMEOUT, async {
            while let Some(event) = events.next().await {
                let leaf_infos: &[LeafInfo<SeqTypes>] = match &event {
                    CoordinatorEvent::NewDecide { leaf_infos, .. } => leaf_infos,
                    _ => continue,
                };
                for LeafInfo { leaf, .. } in leaf_infos {
                    if leaf.height() <= height_before_restart {
                        continue;
                    }
                    let membership = match coordinator.membership_for_epoch(
                        leaf.epoch(EPOCH_HEIGHT)
                            .expect("new-protocol leaves have an epoch"),
                    ) {
                        Ok(membership) => membership,
                        Err(err) => {
                            tracing::warn!(
                                height = leaf.height(),
                                %err,
                                "no membership for epoch",
                            );
                            continue;
                        },
                    };
                    match membership.leader(leaf.view_number()) {
                        Ok(leader) if leader == node_1_key => return Some(leaf.height()),
                        Ok(_) => {},
                        Err(err) => {
                            tracing::warn!(view = ?leaf.view_number(), %err, "leader unresolved");
                        },
                    }
                }
            }
            None
        })
        .await
        .context("restarted node's event stream stalled")?;
        let proposed = proposed.context("restarted node's event stream ended")?;
        tracing::info!(proposed, "restarted node proposed a decided block");

        Ok(())
    }

    #[apply(sql_data_sources)]
    async fn test_epoch_reward_total_distributed_rewards<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        // Epochs 1-3: No rewards distributed (total_reward_distributed = 0)
        // Epoch 4: Rewards only distributed in the LAST block
        // Epoch 5: All blocks before last have same total as epoch 4 last block,
        //          last block has higher total because of new distribution
        const EPOCH_HEIGHT: u64 = 10;
        const NUM_NODES: usize = 5;

        let network_config = TestConfigBuilder::default()
            .epoch_height(EPOCH_HEIGHT)
            .build();

        let api_port = reserve_tcp_port().expect("No ports free for query service");

        let (storage, persistence) = node_storage::<D, NUM_NODES>().await;

        let config = TestNetworkConfigBuilder::with_num_nodes()
            .api_config(D::options(&storage[0], Options::with_port(api_port)))
            .network_config(network_config)
            .persistences(persistence.clone())
            .build();

        let _network = TestNetwork::new(config, TEST_UPGRADE).await;
        let client: Client<ClientErr, SequencerApiVersion> =
            Client::new(format!("http://localhost:{api_port}").parse().unwrap());

        let height_client: Client<ClientErr, StaticVersion<0, 1>> =
            Client::new(format!("http://localhost:{api_port}").parse().unwrap());
        wait_until_block_height(&height_client, "node/block-height", EPOCH_HEIGHT * 5).await;

        let mut leaves = client
            .socket("availability/stream/leaves/0")
            .subscribe::<LeafQueryData<SeqTypes>>()
            .await
            .unwrap();

        while let Some(leaf) = leaves.next().await {
            let leaf = leaf.unwrap();
            let header = leaf.header();
            let height = header.height();

            let total_distributed = header.total_reward_distributed().unwrap();
            assert_eq!(total_distributed.0, U256::ZERO,);

            if height == EPOCH_HEIGHT * 3 {
                break;
            }
        }

        while let Some(leaf) = leaves.next().await {
            let leaf = leaf.unwrap();
            let header = leaf.header();
            let height = header.height();

            let total_distributed = header.total_reward_distributed().unwrap();

            if height < EPOCH_HEIGHT * 4 {
                assert_eq!(total_distributed.0, U256::ZERO,);
            } else {
                assert!(total_distributed.0 > U256::ZERO,);
                break;
            }
        }

        let epoch4_last_reward = {
            let header = client
                .get::<Header>(&format!("availability/header/{}", EPOCH_HEIGHT * 4))
                .send()
                .await
                .unwrap();
            header.total_reward_distributed().unwrap()
        };

        assert!(
            epoch4_last_reward.0 > U256::ZERO,
            "epoch 4 last block should have positive rewards"
        );

        while let Some(leaf) = leaves.next().await {
            let leaf = leaf.unwrap();
            let header = leaf.header();
            let height = header.height();

            let total_distributed = header.total_reward_distributed().unwrap();

            if height < EPOCH_HEIGHT * 5 {
                assert_eq!(total_distributed, epoch4_last_reward,);
            } else {
                assert!(total_distributed.0 > epoch4_last_reward.0,);
                break;
            }
        }

        Ok(())
    }

    // test actual rewards
    // todo: test each account rewards by querying merklized state api
    #[apply(sql_data_sources)]
    async fn test_reward_state_v2_epoch_distribution<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        const EPOCH_HEIGHT: u64 = 10;
        const NUM_NODES: usize = 5;
        const NUM_EPOCHS: u64 = 6;

        let network_config = TestConfigBuilder::default()
            .epoch_height(EPOCH_HEIGHT)
            .build();

        let api_port = reserve_tcp_port().expect("No ports free for query service");

        let (storage, persistence) = node_storage::<D, NUM_NODES>().await;

        let config = TestNetworkConfigBuilder::with_num_nodes()
            .api_config(D::options(&storage[0], Options::with_port(api_port)))
            .network_config(network_config)
            .persistences(persistence.clone())
            .build();

        let network = TestNetwork::new(config, TEST_UPGRADE).await;
        let client: Client<ClientErr, SequencerApiVersion> =
            Client::new(format!("http://localhost:{api_port}").parse().unwrap());

        let coordinator = network.server.node_state().coordinator;
        assert_epoch_reward_totals(
            &client,
            &coordinator,
            EPOCH_HEIGHT,
            NUM_EPOCHS * EPOCH_HEIGHT,
        )
        .await;

        Ok(())
    }

    /// Verifies that the `leader_counts` array in V5+ headers is correct.
    #[apply(sql_data_sources)]
    async fn test_epoch_leader_counts<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        const EPOCH_HEIGHT: u64 = 10;
        const NUM_NODES: usize = 5;
        const NUM_EPOCHS: u64 = 6;

        let network_config = TestConfigBuilder::default()
            .epoch_height(EPOCH_HEIGHT)
            .build();

        let api_port = reserve_tcp_port().expect("No ports free for query service");

        let (storage, persistence) = node_storage::<D, NUM_NODES>().await;

        let config = TestNetworkConfigBuilder::with_num_nodes()
            .api_config(D::options(&storage[0], Options::with_port(api_port)))
            .network_config(network_config)
            .persistences(persistence.clone())
            .build();

        let network = TestNetwork::new(config, TEST_UPGRADE).await;
        let client: Client<ClientErr, SequencerApiVersion> =
            Client::new(format!("http://localhost:{api_port}").parse().unwrap());

        let coordinator = network.server.node_state().coordinator;
        assert_epoch_leader_counts(
            &client,
            &coordinator,
            EPOCH_HEIGHT,
            NUM_EPOCHS * EPOCH_HEIGHT,
        )
        .await;

        Ok(())
    }

    /// Mainnet's 0.5 blocks were produced by legacy consensus, so a replayed 0.5 chain is what
    /// keeps checking their reward totals and leader counts.
    #[apply(sql_data_sources)]
    async fn test_legacy_epoch_rewards_and_leader_counts<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        let chain = LegacyChain::load("v5")?;
        let replay = chain.replay::<D>().await?;
        let epoch_height = chain.epoch_height();
        let coordinator = replay.node.node_state().coordinator;

        assert_epoch_reward_totals(&replay.client, &coordinator, epoch_height, chain.tip()).await;
        assert_epoch_leader_counts(&replay.client, &coordinator, epoch_height, chain.tip()).await;
        Ok(())
    }

    /// Checks `total_reward_distributed` in every header up to `last` against the epoch block
    /// rewards.
    async fn assert_epoch_reward_totals(
        client: &Client<ClientErr, SequencerApiVersion>,
        coordinator: &EpochMembershipCoordinator<SeqTypes>,
        epoch_height: u64,
        last: u64,
    ) {
        let mut expected_total_distributed = U256::ZERO;
        let mut leaves = client
            .socket("availability/stream/leaves/0")
            .subscribe::<LeafQueryData<SeqTypes>>()
            .await
            .unwrap();

        while let Some(leaf) = leaves.next().await {
            let leaf = leaf.unwrap();
            let header = leaf.header();
            let height = header.height();
            let epoch = epoch_from_block_number(height, epoch_height);
            let header_total_distributed = header
                .total_reward_distributed()
                .expect("total_reward_distributed should exist");

            if epoch > 3 && height % epoch_height == 0 {
                let prev_block_reward = coordinator
                    .membership()
                    .epoch_block_reward(EpochNumber::new(epoch - 1))
                    .expect("epoch block reward should exist");
                expected_total_distributed += prev_block_reward.0 * U256::from(epoch_height);
            }

            assert_eq!(
                header_total_distributed.0, expected_total_distributed,
                "total_reward_distributed mismatch at height {height}"
            );

            if height >= last {
                break;
            }
        }
    }

    /// Checks each header's `leader_counts` up to `last` against the leaders of the epoch's blocks
    /// so far.
    async fn assert_epoch_leader_counts(
        client: &Client<ClientErr, SequencerApiVersion>,
        coordinator: &EpochMembershipCoordinator<SeqTypes>,
        epoch_height: u64,
        last: u64,
    ) {
        let mut expected_counts: HashMap<Address, u16> = HashMap::new();
        let mut leaves = client
            .socket("availability/stream/leaves/0")
            .subscribe::<LeafQueryData<SeqTypes>>()
            .await
            .unwrap();

        while let Some(leaf) = leaves.next().await {
            let leaf = leaf.unwrap();
            let header = leaf.header();
            let height = header.height();
            let epoch = epoch_from_block_number(height, epoch_height);
            if epoch <= 2 {
                continue;
            }

            let header_leader_counts = header
                .leader_counts()
                .expect("V5+ header must have leader_counts");
            if (height - 1) % epoch_height == 0 {
                expected_counts.clear();
            }

            let snapshot = coordinator
                .membership()
                .snapshot(EpochNumber::new(epoch))
                .expect("committee for epoch_number");
            let leader = snapshot
                .leader(leaf.leaf().view_number())
                .expect("leader should exist");
            let leader_address = snapshot
                .validator_config(&leader)
                .expect("leader should have an address")
                .account;
            *expected_counts.entry(leader_address).or_insert(0) += 1;

            let header_counts: HashMap<Address, u16> =
                ValidatorLeaderCounts::new(&snapshot, *header_leader_counts)
                    .expect("ValidatorLeaderCounts should build from header leader_counts")
                    .active_leaders()
                    .map(|(v, count)| (v.account, count))
                    .collect();
            assert_eq!(
                header_counts, expected_counts,
                "leader_counts mismatch at height {height} (epoch {epoch})"
            );

            if height % epoch_height == 0 {
                let total: u16 = expected_counts.values().sum();
                assert_eq!(
                    total, epoch_height as u16,
                    "total leader_counts at epoch boundary should equal the epoch height at \
                     height {height}"
                );
            }

            if height >= last {
                break;
            }
        }
    }

    #[apply(sql_data_sources)]
    async fn test_node_stake_table_api<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        let epoch_height = 20;

        let network_config = TestConfigBuilder::default()
            .epoch_height(epoch_height)
            .build();

        let api_port = reserve_tcp_port().expect("OS should have ephemeral ports available");

        const NUM_NODES: usize = 2;
        // Initialize nodes.
        let (storage, persistence) = node_storage::<D, NUM_NODES>().await;

        let config = TestNetworkConfigBuilder::with_num_nodes()
            .api_config(D::options(&storage[0], Options::with_port(api_port)))
            .network_config(network_config)
            .persistences(persistence.clone())
            .build();

        let _network = TestNetwork::new(config, TEST_UPGRADE).await;

        let client: Client<ClientErr, SequencerApiVersion> =
            Client::new(format!("http://localhost:{api_port}").parse().unwrap());

        // wait for atleast 2 epochs
        let _blocks = client
            .socket("availability/stream/blocks/0")
            .subscribe::<BlockQueryData<SeqTypes>>()
            .await
            .unwrap()
            .take(40)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();

        for i in 1..=3 {
            let _st = client
                .get::<Vec<PeerConfig<SeqTypes>>>(&format!("node/stake-table/{}", i as u64))
                .send()
                .await
                .expect("failed to get stake table");
        }

        let _st = client
            .get::<StakeTableWithEpochNumber<SeqTypes>>("node/stake-table/current")
            .send()
            .await
            .expect("failed to get stake table");
    }

    /// Where the mock LC contract is finalized when the validator starts.
    enum LcContractAt {
        /// A fixed block height, with the network run to `network_epoch`.
        Height { height: u64, network_epoch: u64 },
        /// The newest block the network decided.
        NetworkTip,
        /// Finalized at `height` with the commitment of the header at `height - 1`, which no
        /// header at `height` matches: every seed attempt fails and the validator walks.
        MismatchedCommitment { height: u64, network_epoch: u64 },
    }

    /// A validator that starts with the LC contract finalized at `lc_contract_height` while the
    /// network is at the network epoch (`TIP_NETWORK_EPOCH` for `NetworkTip`), is seeded by its
    /// post-start catchup and votes.
    ///
    /// Six validators run to `STOPPED_AT_EPOCH`, node 1 is stopped, the network runs on to
    /// the network epoch, the mock LC contract is set to the header at `lc_contract_height`, and
    /// node 1 starts again from `storage`: empty, or its own stale storage. It has no HTTP state
    /// peers.
    async fn validator_joins_over_cliquenet<D: TestableSqlDataSource>(
        lc_contract: LcContractAt,
        fresh_storage: bool,
    ) {
        const EPOCH_HEIGHT: u64 = 10;
        const NUM_NODES: usize = 6;
        const STOPPED_AT_EPOCH: u64 = 2;
        // One more epoch below the tip, so that epochs lie between the genesis pair and the window.
        const TIP_NETWORK_EPOCH: u64 = 8;
        const JOIN_TIMEOUT: Duration = Duration::from_secs(240);

        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let network_config = TestConfigBuilder::default()
            .epoch_height(EPOCH_HEIGHT)
            .build();
        let (storage, persistence_options) = node_storage::<D, NUM_NODES>().await;
        let catchup_peers = std::array::from_fn(|_| {
            StatePeers::<StaticVersion<0, 1>>::from_urls(
                vec![format!("http://localhost:{port}").parse().unwrap()],
                Default::default(),
                Duration::from_secs(2),
                &NoMetrics,
            )
        });
        let config = TestNetworkConfigBuilder::<NUM_NODES, _, _>::with_num_nodes()
            .api_config(D::options(&storage[0], Options::with_port(port)))
            .network_config(network_config)
            .persistences(persistence_options.clone())
            .catchups(catchup_peers)
            .build();
        let mut network = TestNetwork::new(config, TEST_UPGRADE).await;
        let state = network.genesis_state(0);

        let mut events = network.peers[0].event_stream();
        wait_for_epochs(&mut events, EPOCH_HEIGHT, STOPPED_AT_EPOCH).await;
        network.peers.remove(0);

        let mut events = network.server.event_stream();
        let network_epoch = match lc_contract {
            LcContractAt::Height { network_epoch, .. }
            | LcContractAt::MismatchedCommitment { network_epoch, .. } => network_epoch,
            LcContractAt::NetworkTip => TIP_NETWORK_EPOCH,
        };
        wait_for_epochs(&mut events, EPOCH_HEIGHT, network_epoch).await;

        let client: Client<ClientErr, SequencerApiVersion> =
            Client::new(format!("http://localhost:{port}").parse().unwrap());
        let header: Header = match lc_contract {
            LcContractAt::Height { height, .. }
            | LcContractAt::MismatchedCommitment { height, .. } => client
                .get(&format!("availability/header/{height}"))
                .send()
                .await
                .unwrap(),
            LcContractAt::NetworkTip => network.server.decided_leaf().await.block_header().clone(),
        };
        let commitment_header: Header = match lc_contract {
            LcContractAt::MismatchedCommitment { height, .. } => client
                .get(&format!("availability/header/{}", height - 1))
                .send()
                .await
                .unwrap(),
            LcContractAt::Height { .. } | LcContractAt::NetworkTip => header.clone(),
        };
        let lc_contract_height = header.height();
        network
            .cfg
            .set_lc_contract_finalized_state(
                network
                    .contracts
                    .as_ref()
                    .expect("the network deploys contracts"),
                &header,
                &commitment_header,
            )
            .await
            .unwrap();

        let metrics = PrometheusMetrics::default();
        // Dropping it stops the temporary database, so it lives to the end of the test.
        let fresh_db = if fresh_storage {
            Some(D::create_storage().await)
        } else {
            None
        };
        let options = match &fresh_db {
            Some(storage) => <D as TestableSequencerDataSource>::persistence_options(storage),
            None => persistence_options[1].clone(),
        };
        let node = network
            .cfg
            .init_node(
                1,
                state,
                options,
                None::<NullStateCatchup>,
                None,
                &metrics,
                test_helpers::STAKE_TABLE_CAPACITY_FOR_TEST,
                NullEventConsumer,
                TEST_UPGRADE,
                Default::default(),
            )
            .await;

        // The post-start catchup seeds the window from the LC contract.
        let mut events = node.event_stream();
        node.start_consensus().await;
        let seed_epoch = epoch_from_block_number(lc_contract_height, EPOCH_HEIGHT);
        // Past the end of the seed epoch and of the next one, where block rewards are read.
        let height = network
            .server
            .decided_leaf()
            .await
            .height()
            .max((seed_epoch + 1) * EPOCH_HEIGHT);
        timeout(JOIN_TIMEOUT, async {
            while let Some(event) = events.next().await {
                if let CoordinatorEvent::NewDecide { leaf_infos, .. } = event
                    && leaf_infos[0].leaf.height() > height
                {
                    return;
                }
            }
            panic!("event stream ended before the node decided past height {height}");
        })
        .await
        .expect("the joined node did not decide with the network");

        let export = metrics.export().unwrap();
        let seeds = metric_value(&export, "catchup_lc_contract_seeds");
        match lc_contract {
            LcContractAt::MismatchedCommitment { .. } => {
                assert_eq!(seeds, Some(0.0), "a seed succeeded:\n{export}")
            },
            LcContractAt::Height { .. } | LcContractAt::NetworkTip => {
                assert!(seeds >= Some(1.0), "no seed ran:\n{export}")
            },
        }

        // A fresh node holds only the seeded window; the backfill stores the epochs below it.
        if fresh_storage && seeds >= Some(1.0) && seed_epoch > 7 {
            timeout(Duration::from_secs(60), async {
                loop {
                    let export = metrics.export().unwrap();
                    if metric_value(&export, "catchup_stake_table_backfill_stored") >= Some(1.0)
                        && metric_value(&export, "catchup_stake_table_backfill_missing_epochs")
                            == Some(0.0)
                    {
                        return;
                    }
                    sleep(Duration::from_millis(500)).await;
                }
            })
            .await
            .expect("the stake table backfill did not store the skipped epochs");
        }

        let coordinator = node.node_state().coordinator;
        // A fresh node's whole window has rewards; a stale one holds older epochs it already had.
        let first_rewarded = if fresh_storage {
            seed_epoch.saturating_sub(3).max(3)
        } else {
            seed_epoch - 1
        };
        for epoch in first_rewarded..=seed_epoch + 1 {
            assert!(
                coordinator
                    .membership()
                    .snapshot(EpochNumber::new(epoch))
                    .and_then(|snapshot| snapshot.epoch_block_reward())
                    .is_some(),
                "no block reward for epoch {epoch}"
            );
        }

        // A fresh node holds the seeded window only, which starts at most 4 epochs below its top:
        // the epochs below it stay empty until something asks for one, which is a second seed that
        // follows its target and leaves the window held.
        let skipped = EpochNumber::new(seed_epoch.saturating_sub(5));
        if fresh_storage && *skipped > 2 {
            assert!(
                coordinator.membership().snapshot(skipped).is_none(),
                "epoch {skipped} below the seeded window was walked"
            );
            assert!(
                coordinator.membership_for_epoch(skipped).is_err(),
                "epoch {skipped} below the seeded window is held"
            );
            coordinator
                .wait_for_catchup(skipped)
                .await
                .expect("catchup below the seeded window");
            for epoch in (seed_epoch - 3..=seed_epoch + 1).chain([*skipped]) {
                assert!(
                    coordinator
                        .membership()
                        .snapshot(EpochNumber::new(epoch))
                        .is_some(),
                    "epoch {epoch} is not held after catching up to epoch {skipped}"
                );
            }
        }
    }

    /// Covers `TEST:fresh-validator-joins-over-cliquenet-ok`: fresh storage, LC contract at height
    /// 82 in epoch 9 while the network is past it, in epoch 10. The window is epochs 6 to 10, so
    /// the block reward of epoch 6 reads the preceding root, the root of epoch 3.
    #[apply(sql_data_sources)]
    async fn test_new_protocol_fresh_validator_joins_over_cliquenet<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) {
        validator_joins_over_cliquenet::<D>(
            LcContractAt::Height {
                height: 82,
                network_epoch: 10,
            },
            true,
        )
        .await;
    }

    /// The LC contract is in the network's current epoch: the node crosses the end of that epoch
    /// and of the next one, where it reads block rewards.
    #[apply(sql_data_sources)]
    async fn test_new_protocol_fresh_validator_joins_at_epoch_boundary<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) {
        validator_joins_over_cliquenet::<D>(LcContractAt::NetworkTip, true).await;
    }

    /// Prover lag: the LC contract is at height 35 (the root of epoch 4) while the network is at
    /// epoch 7, so the seed at epoch 4 is followed by the walk.
    #[apply(sql_data_sources)]
    async fn test_new_protocol_fresh_validator_joins_with_prover_lag<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) {
        validator_joins_over_cliquenet::<D>(
            LcContractAt::Height {
                height: 35,
                network_epoch: 7,
            },
            true,
        )
        .await;
    }

    /// `TEST:restart-more-than-lookahead-behind-reaches-current-ok`: stored anchor in epoch 2, the
    /// network in epoch 7: the restart is seeded and reaches the current epoch.
    #[apply(sql_data_sources)]
    async fn test_new_protocol_restart_more_than_lookahead_behind_reaches_current<
        D: TestableSqlDataSource,
    >(
        _d: PhantomData<D>,
    ) {
        validator_joins_over_cliquenet::<D>(
            LcContractAt::Height {
                height: 62,
                network_epoch: 7,
            },
            false,
        )
        .await;
    }

    /// The LC contract commits to another header than the one at its height, so every seed attempt
    /// fails. Stored anchor in epoch 2, the network in epoch 7: the restart walks to the current
    /// epoch, 5 epochs, above the 2 that trigger a seed.
    #[apply(sql_data_sources)]
    async fn test_new_protocol_validator_walks_when_the_seed_fails<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) {
        validator_joins_over_cliquenet::<D>(
            LcContractAt::MismatchedCommitment {
                height: 62,
                network_epoch: 7,
            },
            false,
        )
        .await;
    }

    #[apply(sql_data_sources)]
    async fn test_epoch_stake_table_catchup<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        const EPOCH_HEIGHT: u64 = 10;
        const NUM_NODES: usize = 6;

        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");

        let network_config = TestConfigBuilder::default()
            .epoch_height(EPOCH_HEIGHT)
            .build();

        // Initialize storage for each node
        let (storage, persistence_options) = node_storage::<D, NUM_NODES>().await;

        // setup catchup peers
        let catchup_peers = std::array::from_fn(|_| {
            StatePeers::<StaticVersion<0, 1>>::from_urls(
                vec![format!("http://localhost:{port}").parse().unwrap()],
                Default::default(),
                Duration::from_secs(2),
                &NoMetrics,
            )
        });
        let config = TestNetworkConfigBuilder::<NUM_NODES, _, _>::with_num_nodes()
            .api_config(D::options(&storage[0], Options::with_port(port)))
            .network_config(network_config)
            .persistences(persistence_options.clone())
            .catchups(catchup_peers)
            .build();
        let mut network = TestNetwork::new(config, TEST_UPGRADE).await;
        let state = network.genesis_state(0);

        // Wait for the peer 0 (node 1) to advance past three epochs
        let mut events = network.peers[0].event_stream();
        while let Some(event) = events.next().await {
            if let CoordinatorEvent::NewDecide {
                leaf_infos: leaf_chain,
                ..
            } = event
            {
                let height = leaf_chain[0].leaf.height();
                tracing::info!("Node 0 decided at height: {height}");
                if height > EPOCH_HEIGHT * 3 {
                    break;
                }
            }
        }

        // Shutdown and remove node 1 to simulate falling behind
        tracing::info!("Shutting down peer 0");
        network.peers.remove(0);

        // Wait for epochs to progress with node 1 offline
        let mut events = network.server.event_stream();
        while let Some(event) = events.next().await {
            if let CoordinatorEvent::NewDecide {
                leaf_infos: leaf_chain,
                ..
            } = event
            {
                let height = leaf_chain[0].leaf.height();
                if height > EPOCH_HEIGHT * 7 {
                    break;
                }
            }
        }

        // add node 1 to the network with fresh storage
        let storage = D::create_storage().await;
        let options = <D as TestableSequencerDataSource>::persistence_options(&storage);
        tracing::info!("Restarting peer 0");
        let node = network
            .cfg
            .init_node(
                1,
                state,
                options,
                Some(StatePeers::<StaticVersion<0, 1>>::from_urls(
                    vec![format!("http://localhost:{port}").parse().unwrap()],
                    Default::default(),
                    Duration::from_secs(2),
                    &NoMetrics,
                )),
                None,
                &NoMetrics,
                test_helpers::STAKE_TABLE_CAPACITY_FOR_TEST,
                NullEventConsumer,
                TEST_UPGRADE,
                Default::default(),
            )
            .await;

        let coordinator = node.node_state().coordinator;
        let server_node_state = network.server.node_state();
        let server_coordinator = server_node_state.coordinator;
        // Verify that the restarted node catches up for each epoch
        for epoch_num in 1..=7 {
            let epoch = EpochNumber::new(epoch_num);
            let node_em = match coordinator.membership_for_epoch(epoch) {
                Ok(em) => em,
                Err(_) => coordinator.wait_for_catchup(epoch).await.unwrap(),
            };
            let server_em = match server_coordinator.membership_for_epoch(epoch) {
                Ok(em) => em,
                Err(_) => server_coordinator.wait_for_catchup(epoch).await.unwrap(),
            };

            println!("have stake table for epoch = {epoch_num}");

            let node_stake_table = HSStakeTable::from_iter(node_em.stake_table());
            let stake_table = HSStakeTable::from_iter(server_em.stake_table());
            println!("asserting stake table for epoch = {epoch_num}");

            assert_eq!(
                node_stake_table, stake_table,
                "Stake table mismatch for epoch {epoch_num}",
            );
        }
    }

    #[apply(sql_data_sources)]
    async fn test_epoch_stake_table_catchup_stress<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        const EPOCH_HEIGHT: u64 = 10;
        const NUM_NODES: usize = 6;

        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");

        let network_config = TestConfigBuilder::default()
            .epoch_height(EPOCH_HEIGHT)
            .build();

        // Initialize storage for each node
        let (storage, persistence_options) = node_storage::<D, NUM_NODES>().await;

        // setup catchup peers
        let catchup_peers = std::array::from_fn(|_| {
            StatePeers::<StaticVersion<0, 1>>::from_urls(
                vec![format!("http://localhost:{port}").parse().unwrap()],
                Default::default(),
                Duration::from_secs(2),
                &NoMetrics,
            )
        });
        let config = TestNetworkConfigBuilder::<NUM_NODES, _, _>::with_num_nodes()
            .api_config(D::options(&storage[0], Options::with_port(port)))
            .network_config(network_config)
            .persistences(persistence_options.clone())
            .catchups(catchup_peers)
            .build();
        let mut network = TestNetwork::new(config, TEST_UPGRADE).await;
        let state = network.genesis_state(0);

        // Wait for the peer 0 (node 1) to advance past three epochs
        let mut events = network.peers[0].event_stream();
        while let Some(event) = events.next().await {
            if let CoordinatorEvent::NewDecide {
                leaf_infos: leaf_chain,
                ..
            } = event
            {
                let height = leaf_chain[0].leaf.height();
                tracing::info!("Node 0 decided at height: {height}");
                if height > EPOCH_HEIGHT * 3 {
                    break;
                }
            }
        }

        // Shutdown and remove node 1 to simulate falling behind
        tracing::info!("Shutting down peer 0");
        network.peers.remove(0);

        // Wait for epochs to progress with node 1 offline
        let mut events = network.server.event_stream();
        while let Some(event) = events.next().await {
            if let CoordinatorEvent::NewDecide {
                leaf_infos: leaf_chain,
                ..
            } = event
            {
                let height = leaf_chain[0].leaf.height();
                tracing::info!("Server decided at height: {height}");
                //  until 7 epochs
                if height > EPOCH_HEIGHT * 7 {
                    break;
                }
            }
        }

        // add node 1 to the network with fresh storage
        let storage = D::create_storage().await;
        let options = <D as TestableSequencerDataSource>::persistence_options(&storage);

        tracing::info!("Restarting peer 0");
        let node = network
            .cfg
            .init_node(
                1,
                state,
                options,
                Some(StatePeers::<StaticVersion<0, 1>>::from_urls(
                    vec![format!("http://localhost:{port}").parse().unwrap()],
                    Default::default(),
                    Duration::from_secs(2),
                    &NoMetrics,
                )),
                None,
                &NoMetrics,
                test_helpers::STAKE_TABLE_CAPACITY_FOR_TEST,
                NullEventConsumer,
                TEST_UPGRADE,
                Default::default(),
            )
            .await;

        let coordinator = node.node_state().coordinator;

        let server_node_state = network.server.node_state();
        let server_coordinator = server_node_state.coordinator;

        // Trigger catchup for all epochs in quick succession and in random order
        let mut rand_epochs: Vec<_> = (1..=7).collect();
        rand_epochs.shuffle(&mut rand::thread_rng());
        println!("trigger catchup in this order: {rand_epochs:?}");
        for epoch_num in rand_epochs {
            let epoch = EpochNumber::new(epoch_num);
            let _ = coordinator.membership_for_epoch(epoch);
        }

        // Verify that the restarted node catches up for each epoch
        for epoch_num in 1..=7 {
            println!("getting stake table for epoch = {epoch_num}");
            let epoch = EpochNumber::new(epoch_num);
            let node_em = coordinator.wait_for_catchup(epoch).await.unwrap();
            let server_em = match server_coordinator.membership_for_epoch(epoch) {
                Ok(em) => em,
                Err(_) => server_coordinator.wait_for_catchup(epoch).await.unwrap(),
            };

            println!("have stake table for epoch = {epoch_num}");

            let node_stake_table = HSStakeTable::from_iter(node_em.stake_table());
            let stake_table = HSStakeTable::from_iter(server_em.stake_table());

            println!("asserting stake table for epoch = {epoch_num}");

            assert_eq!(
                node_stake_table, stake_table,
                "Stake table mismatch for epoch {epoch_num}",
            );
        }
    }

    #[apply(sql_data_sources)]
    async fn test_merklized_state_catchup_on_restart<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        // This test verifies that a query node can catch up on
        // merklized state after being offline for multiple epochs.
        //
        // Steps:
        // 1. Start a test network with 5 sequencer nodes.
        // 2. Start a separate node with the query module enabled, connected to the network.
        //    - This node stores merklized state
        // 3. Shut down the query node after 1 epoch.
        // 4. Allow the network to progress 3 more epochs (query node remains offline).
        // 5. Restart the query node.
        //    - The node is expected to reconstruct or catch up on its own
        use espresso_types::{DECAF_CHAIN_ID, v0_3::ChainConfig};

        const EPOCH_HEIGHT: u64 = 10;

        let network_config = TestConfigBuilder::default()
            .epoch_height(EPOCH_HEIGHT)
            .build();

        let api_port = reserve_tcp_port().expect("OS should have ephemeral ports available");

        tracing::info!("API PORT = {api_port}");
        const NUM_NODES: usize = 5;

        let (storage, persistence) = node_storage::<D, NUM_NODES>().await;

        // The light client skips epoch-root stake-table-hash verification for pre-DRB headers only
        // on the Decaf chain id, so use it to keep the V3->V4 catchup path covered. The stake
        // table deploy in `TestNetwork::new` keeps the chain id from `state[0]`.
        let decaf_state = ValidatedState {
            chain_config: ChainConfig {
                chain_id: DECAF_CHAIN_ID,
                ..Default::default()
            }
            .into(),
            ..Default::default()
        };

        let config = TestNetworkConfigBuilder::with_num_nodes()
            .api_config(D::options(
                &storage[0],
                Options::with_port(api_port).catchup(Default::default()),
            ))
            .network_config(network_config)
            .persistences(persistence.clone())
            .states(std::array::from_fn(|_| decaf_state.clone()))
            .build();
        let mut network = TestNetwork::new(config, TEST_UPGRADE).await;
        let state = network.genesis_state(0);

        // Remove peer 0 and restart it with the query module enabled.
        // Adding an additional node to the test network is not straight forward,
        // as the keys have already been initialized in the config above.
        // So, we remove this node and re-add it using the same index.
        network.peers[0].shut_down().await;
        network.peers.remove(0);
        let node_0_storage = &storage[1];
        let node_0_persistence = persistence[1].clone();
        let node_0_port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        tracing::info!("node_0_port {node_0_port}");
        // enable query module with api peers
        let opt = Options::with_port(node_0_port).query_sql(
            Query {
                peers: vec![format!("http://localhost:{api_port}").parse().unwrap()],
                ..Default::default()
            },
            D::tmp_options(node_0_storage),
        );

        // start the query node so that it builds the merklized state
        let mut node_0 = opt
            .clone()
            .serve(|metrics, consumer, storage, _| {
                let cfg = network.cfg.clone();
                let node_0_persistence = node_0_persistence.clone();
                let state = state.clone();
                async move {
                    Ok(cfg
                        .init_node(
                            1,
                            state,
                            node_0_persistence.clone(),
                            Some(StatePeers::<StaticVersion<0, 1>>::from_urls(
                                vec![format!("http://localhost:{api_port}").parse().unwrap()],
                                Default::default(),
                                Duration::from_secs(2),
                                &NoMetrics,
                            )),
                            storage,
                            &*metrics,
                            test_helpers::STAKE_TABLE_CAPACITY_FOR_TEST,
                            consumer,
                            TEST_UPGRADE,
                            Default::default(),
                        )
                        .await)
                }
                .boxed()
            })
            .await
            .unwrap();
        node_0.start_consensus().await;

        let mut events = network.peers[2].event_stream();
        // wait for 1 epoch
        wait_for_epochs(&mut events, EPOCH_HEIGHT, 1).await;

        // Shut the node down for 3 epochs. Await it so its cliquenet listener releases its port
        // before the restarted node binds the same address.
        node_0.shut_down().await;

        // wait for 4 epochs
        wait_for_epochs(&mut events, EPOCH_HEIGHT, 4).await;

        // start the node again.
        tracing::info!("restarting node");
        let node_0 = opt
            .serve(|metrics, consumer, storage, _| {
                let cfg = network.cfg.clone();
                async move {
                    Ok(cfg
                        .init_node(
                            1,
                            state,
                            node_0_persistence,
                            Some(StatePeers::<StaticVersion<0, 1>>::from_urls(
                                vec![format!("http://localhost:{api_port}").parse().unwrap()],
                                Default::default(),
                                Duration::from_secs(2),
                                &NoMetrics,
                            )),
                            storage,
                            &*metrics,
                            test_helpers::STAKE_TABLE_CAPACITY_FOR_TEST,
                            consumer,
                            TEST_UPGRADE,
                            Default::default(),
                        )
                        .await)
                }
                .boxed()
            })
            .await
            .unwrap();
        node_0.start_consensus().await;

        let client: Client<ClientErr, SequencerApiVersion> =
            Client::new(format!("http://localhost:{node_0_port}").parse().unwrap());
        client.connect(None).await;

        wait_for_epochs(&mut events, EPOCH_HEIGHT, 6).await;

        let epoch_7_block = EPOCH_HEIGHT * 6 + 1;

        // check that the node's state has reward accounts
        let mut retries = 0;
        loop {
            sleep(Duration::from_secs(1)).await;
            let leaves = node_0
                .decided_state()
                .await
                .map_or(0, |state| state.reward_merkle_tree_v2.num_leaves());

            if leaves > 0 {
                tracing::info!("Node's state has reward accounts");
                break;
            }

            retries += 1;
            if retries > 120 {
                panic!("max retries reached. failed to catchup reward state");
            }
        }

        retries = 0;
        // check that the node has stored atleast 6 epochs merklized state in persistence
        loop {
            sleep(Duration::from_secs(3)).await;

            let bh = client
                .get::<u64>("block-state/block-height")
                .send()
                .await
                .expect("block height not found");

            tracing::info!("block state: block height={bh}");
            if bh > epoch_7_block {
                break;
            }

            retries += 1;
            if retries > 30 {
                panic!(
                    "max retries reached. block state block height is less than epoch 7 start \
                     block"
                );
            }
        }

        let decided_leaf = node_0.decided_leaf().await;
        let state = node_0.decided_state().await.unwrap();
        node_0.shutdown_consensus().await;
        tracing::info!(
            height = decided_leaf.height(),
            ?decided_leaf,
            ?state,
            "final state"
        );

        let height = decided_leaf.height();
        let num_leaves = state.block_merkle_tree.num_leaves();
        tracing::info!(height, num_leaves, "checking block merkle tree state");
        state
            .block_merkle_tree
            .lookup(height - 1)
            .expect_ok()
            .unwrap_or_else(|err| {
                panic!(
                    "block state not found ({err:#}):\n{:#?}",
                    state.block_merkle_tree
                )
            });

        Ok(())
    }

    /// A node that was down for longer than its state retention comes back with its merklized
    /// state well behind the chain. The state loop can only continue from its newest snapshot, so
    /// the state pruner must not get ahead of it. Restart a query node behind a pruned height that
    /// an unbounded pruner run has already stamped past its state head, and check that the loop
    /// still resumes and reaches the tip, and that every pruner run from then on stamps below the
    /// state head.
    #[apply(sql_data_sources)]
    async fn test_state_pruner_stays_below_state_head<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        const NUM_NODES: usize = 5;
        // Blocks the chain moves on by while the query node is down, and the margin by which the
        // loop has to get past the stale pruned height before the check ends.
        const GAP: u64 = 10;

        let (storage, persistence) = node_storage::<D, NUM_NODES>().await;
        let api_port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let api_url: Url = format!("http://localhost:{api_port}").parse().unwrap();
        // The query node fetches what it missed from the API node, so the API node serves catchup
        // and light client proofs.
        let config = TestNetworkConfigBuilder::with_num_nodes()
            .api_config(D::options(
                &storage[0],
                Options::with_port(api_port).catchup(Default::default()),
            ))
            .network_config(TestConfigBuilder::default().build())
            .persistences(persistence.clone())
            .build();
        let mut network = TestNetwork::new(config, TEST_UPGRADE).await;
        let genesis_state = network.genesis_state(0);

        // Replace peer 0 with a query node whose state pruner runs every second with zero
        // retention: left to itself, every run would prune right up to the chain tip. Consensus
        // data stays out of it: the test genesis has timestamp 0, so any data retention would
        // delete the genesis leaf the loop's first catchup reads.
        network.peers[0].shut_down().await;
        network.peers.remove(0);
        let query_port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let mut db_opt = D::tmp_options(&storage[1]);
        db_opt.prune = true;
        db_opt.pruning = <persistence::sql::PruningOptions as clap::Parser>::parse_from([
            "pruning",
            "--target-retention",
            "4294967295s",
            "--state-target-retention",
            "0s",
            "--interval",
            "1s",
        ]);
        let start_query_node = {
            let cfg = network.cfg.clone();
            let node_persistence = persistence[1].clone();
            let db_opt = db_opt.clone();
            let api_url = api_url.clone();
            move || {
                serve_query_node(
                    cfg.clone(),
                    genesis_state.clone(),
                    node_persistence.clone(),
                    db_opt.clone(),
                    Options::with_port(query_port),
                    vec![api_url.clone()],
                    api_url.clone(),
                )
            }
        };

        let mut query_node = start_query_node().await;
        let query_client: Client<ClientErr, StaticVersion<0, 1>> =
            Client::new(format!("http://localhost:{query_port}").parse().unwrap());
        assert!(query_client.connect(Some(Duration::from_secs(60))).await);
        let api_client: Client<ClientErr, StaticVersion<0, 1>> = Client::new(api_url.clone());
        assert!(api_client.connect(Some(Duration::from_secs(60))).await);

        // Let the loop build some state, then take the node down while the chain moves on.
        wait_until_block_height(&query_client, "block-state/block-height", 5).await;
        tracing::info!("query node has state; shutting it down");
        query_node.shut_down().await;
        drop(query_node);
        // `shut_down` aborts the server task without waiting for it, so wait for the port before
        // rebinding it.
        timeout(Duration::from_secs(30), async {
            while std::net::TcpListener::bind(("127.0.0.1", query_port)).is_err() {
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .context("shut-down query node did not release its port")?;
        let db = D::connect(&db_opt, StorageConnectionType::Query).await?;
        let (_, head_at_shutdown) = D::state_heights(&db).await?;
        wait_until_block_height(&api_client, "status/block-height", head_at_shutdown + GAP).await;
        // `status/block-height` counts blocks, so the tip is one below it.
        let stale_cursor = api_client.get::<u64>("status/block-height").send().await? - 1;
        tracing::info!(
            head_at_shutdown,
            stale_cursor,
            "chain moved on; restarting query node"
        );

        // A pruner from before the state pruner was bounded by the state head could have stamped
        // past the loop while it was behind. Stamp the tip as such a run would have.
        D::stamp_state_pruned_height(&db, stale_cursor).await?;
        ensure!(
            D::state_heights(&db).await?.0 == Some(stale_cursor),
            "the stale cursor was not stamped"
        );

        // The loop has to resume from its head, get past the stale cursor and reach the tip, and
        // every pruner run from then on has to stamp below the head.
        let _query_node = start_query_node().await;
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let (pruned, head) = D::state_heights(&db).await?;
            let pruned = pruned.context("state pruned height is stamped")?;
            tracing::info!(pruned, head, stale_cursor, "state loop progress");
            if pruned > stale_cursor {
                ensure!(
                    pruned < head,
                    "state pruner passed the state head: pruned {pruned}, head {head}"
                );
                if head > stale_cursor + GAP {
                    break;
                }
            }
            ensure!(
                Instant::now() < deadline,
                "state loop did not get past the stale pruned height {stale_cursor}: pruned \
                 {pruned}, head {head}"
            );
            sleep(Duration::from_millis(200)).await;
        }

        // The head snapshot is served. The loop and the pruner keep moving, so a head read just
        // before a pruner run can be below the cursor by the time the query runs; read it again.
        for attempt in 1.. {
            let (_, head) = D::state_heights(&db).await?;
            let frontier = query_client
                .get::<MerkleProof<Commitment<Header>, u64, Sha3Node, 3>>(&format!(
                    "block-state/{head}/{}",
                    head - 1
                ))
                .send()
                .await;
            match frontier {
                Ok(_) => break,
                Err(err) if attempt < 10 => {
                    tracing::info!(head, %err, "retrying the head frontier query");
                    sleep(Duration::from_millis(200)).await;
                },
                Err(err) => bail!("block frontier at the state head {head} is not served: {err}"),
            }
        }
        Ok(())
    }

    /// When the state loop meets the data pruned height, as on a node that was down for longer
    /// than its data retention.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum DataPruned {
        /// The marker was stamped past the state head while the node was down: the loop finds
        /// its head leaf gone and starts on peers.
        BeforeRestart,
        /// The marker is stamped while the loop waits on the local stream for a leaf that never
        /// comes: the loop has to notice and switch to peers. The loop is put well behind first,
        /// as a long outage would, since a gap above the consensus anchor is re-decided on
        /// restart and cannot be kept open, and the peers stay unreachable until the stamp, since
        /// the fetcher would otherwise fill the gap.
        WhileWaiting,
    }

    /// The availability layer never fetches a leaf at or below the data pruned height, so the
    /// state loop has to get the leaves it still needs from peers, without storing them, and
    /// carry on from the local stream once it is past the pruned height. The leaves come through
    /// the light client, verified against per-epoch stake tables, so the network runs with epochs.
    #[rstest]
    #[case::before_restart(DataPruned::BeforeRestart)]
    #[case::while_waiting(DataPruned::WhileWaiting)]
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_state_loop_fetches_pruned_leaves_from_peers<D: TestableSqlDataSource>(
        #[values(PhantomData::<Postgres>, PhantomData::<Sqlite>)] _d: PhantomData<D>,

        #[case] pruned_when: DataPruned,
    ) -> anyhow::Result<()> {
        const NUM_NODES: usize = 5;
        const EPOCH_HEIGHT: u64 = 10;
        // Leaves the node holds beyond the state head when it goes down, the margin by which the
        // loop has to get past the pruned height before the check ends, and the head the loop is
        // put back to when it has to be left waiting.
        const SYNCED: u64 = 5;
        const GAP: u64 = 10;
        const BEHIND: u64 = 2;

        let storage = join_all((0..NUM_NODES).map(|_| D::create_storage())).await;
        let persistence: [_; NUM_NODES] = storage
            .iter()
            .map(<D as TestableSequencerDataSource>::persistence_options)
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        let api_port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let api_url: Url = format!("http://localhost:{api_port}").parse().unwrap();
        // The API node is the peer the query node fetches leaves from.
        let config = TestNetworkConfigBuilder::with_num_nodes()
            .api_config(D::options(
                &storage[0],
                Options::with_port(api_port).catchup(Default::default()),
            ))
            .network_config(
                TestConfigBuilder::default()
                    .epoch_height(EPOCH_HEIGHT)
                    .build(),
            )
            .persistences(persistence.clone())
            .catchups(std::array::from_fn(|_| {
                StatePeers::<StaticVersion<0, 1>>::from_urls(
                    vec![api_url.clone()],
                    Default::default(),
                    Duration::from_secs(2),
                    &NoMetrics,
                )
            }))
            .pos_hook(
                DelegationConfig::MultipleDelegators,
                StakeTableContractVersion::V3,
                TEST_UPGRADE,
            )
            .await?
            .build();
        let genesis_state = config.states()[0].clone();
        let mut network = TestNetwork::new(config, TEST_UPGRADE).await;

        // Replace peer 0 with a query node. Its availability fetcher gets the given peers: the
        // API node, except when the loop has to be left waiting for a leaf that never arrives.
        network.peers[0].shut_down().await;
        network.peers.remove(0);
        let query_port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let db_opt = D::tmp_options(&storage[1]);
        let start_query_node = {
            let cfg = network.cfg.clone();
            let node_persistence = persistence[1].clone();
            let db_opt = db_opt.clone();
            let api_url = api_url.clone();
            move |availability_peers: Vec<Url>| {
                serve_query_node(
                    cfg.clone(),
                    genesis_state.clone(),
                    node_persistence.clone(),
                    db_opt.clone(),
                    Options::with_port(query_port),
                    availability_peers,
                    api_url.clone(),
                )
            }
        };

        let mut query_node = start_query_node(vec![api_url.clone()]).await;
        let query_client: Client<ClientErr, StaticVersion<0, 1>> =
            Client::new(format!("http://localhost:{query_port}").parse().unwrap());
        assert!(query_client.connect(Some(Duration::from_secs(60))).await);
        let api_client: Client<ClientErr, StaticVersion<0, 1>> = Client::new(api_url.clone());
        assert!(api_client.connect(Some(Duration::from_secs(60))).await);

        // Let the loop build some state, then take the node down while the chain moves on.
        wait_until_block_height(&query_client, "block-state/block-height", 5).await;
        query_node.shut_down().await;
        drop(query_node);
        // `shut_down` aborts the server task without waiting for it, so wait for the port before
        // rebinding it.
        timeout(Duration::from_secs(30), async {
            while std::net::TcpListener::bind(("127.0.0.1", query_port)).is_err() {
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .context("shut-down query node did not release its port")?;
        let db = D::connect(&db_opt, StorageConnectionType::Query).await?;
        let (_, head_at_shutdown) = D::state_heights(&db).await?;
        let local_tip = D::local_block_height(&db).await? - 1;

        let _restarted;
        let pruned = match pruned_when {
            DataPruned::BeforeRestart => {
                // Prune consensus data past the state head, as a pruner run during the downtime
                // would have once the retention passed. A run never stamps past the node's own
                // tip, so first give the node a leaf beyond the marker, as its fetcher would have
                // before the outage outran the loop.
                let synced_tip = local_tip + SYNCED;
                let pruned = synced_tip - 1;
                wait_until_block_height(&api_client, "status/block-height", synced_tip + 1).await;
                let synced_leaf = api_client
                    .get::<LeafQueryData<SeqTypes>>(&format!("availability/leaf/{synced_tip}"))
                    .send()
                    .await?;
                D::insert_leaf(&db, &synced_leaf).await?;
                D::prune_data_to(&db, pruned).await?;
                _restarted = start_query_node(vec![api_url.clone()]).await;
                pruned
            },
            DataPruned::WhileWaiting => {
                // Put the loop behind its own storage and take the leaves above its new head out
                // of local reach. Below the consensus anchor they are never re-decided, and with
                // the peers unreachable they are never fetched. The loop then waits on the stream
                // for the leaf above its head while consensus moves the tip on.
                let proxy_port =
                    reserve_tcp_port().expect("OS should have ephemeral ports available");
                D::set_last_state_height(&db, BEHIND).await?;
                D::delete_data_between(&db, BEHIND, head_at_shutdown).await?;
                _restarted =
                    start_query_node(vec![format!("http://localhost:{proxy_port}").parse()?]).await;
                let deadline = Instant::now() + Duration::from_secs(120);
                loop {
                    if D::local_block_height(&db).await? > local_tip + GAP {
                        break;
                    }
                    ensure!(
                        Instant::now() < deadline,
                        "consensus did not move the local tip past {}",
                        local_tip + GAP
                    );
                    sleep(Duration::from_millis(200)).await;
                }
                let (_, head) = D::state_heights(&db).await?;
                ensure!(
                    head == BEHIND,
                    "the loop moved to {head} without the leaf above {BEHIND}"
                );
                // Now stamp past the height the loop is waiting for, with the old head well below
                // the tip as a real run leaves it, and let the peers through. The fetcher no
                // longer asks them for heights at or below the stamp, so the loop has to.
                let pruned = head_at_shutdown;
                D::prune_data_to(&db, pruned).await?;
                tokio::spawn(forward_tcp(proxy_port, api_port));
                pruned
            },
        };

        // The loop has to get past the pruned height on leaves from the API node, and then follow
        // the local stream.
        let deadline = Instant::now() + Duration::from_secs(180);
        loop {
            let (_, head) = D::state_heights(&db).await?;
            if head > pruned + GAP {
                break;
            }
            ensure!(
                Instant::now() < deadline,
                "state loop did not get past the data pruned height {pruned}: head {head}, \
                 started from {head_at_shutdown}"
            );
            sleep(Duration::from_millis(200)).await;
        }

        // The leaves the loop fetched from peers were not stored: the pruner would only delete
        // them again.
        let stored = D::count_leaves_up_to(&db, pruned).await?;
        ensure!(
            stored == 0,
            "{stored} leaves at or below the data pruned height {pruned} were stored"
        );
        Ok(())
    }

    /// A query node with no state of its own on a pruned database, as a fresh pruned node, starts
    /// its state from a snapshot at a recent epoch boundary, from peers, instead of replaying the
    /// chain from genesis. The loop gets past the next boundary only if the reward tree it fetched
    /// is whole. The snapshot has no fee accounts, and from V0.6 on no block reads one, so the node
    /// answers that the fee state is missing from the boundary on, and pruned below it. A
    /// brand-new database, which the data pruner has not stamped yet, starts from a boundary too,
    /// and marks the blocks below its first block as pruned, so it never fetches them.
    /// A node without a pruner, here one that pruned before and has turned pruning off, still
    /// replays from genesis, on leaves from peers up to the data pruned height.
    #[rstest]
    #[case::recent_boundary(EmptyStateStart::RecentBoundary, true)]
    #[case::fresh_database(EmptyStateStart::RecentBoundary, false)]
    #[case::genesis(EmptyStateStart::Genesis, true)]
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_state_loop_starts_on_pruned_data<D: TestableSqlDataSource>(
        #[values(PhantomData::<Postgres>, PhantomData::<Sqlite>)] _d: PhantomData<D>,
        #[case] expected: EmptyStateStart,
        #[case] stamp_pruned_height: bool,
    ) -> anyhow::Result<()> {
        let network = PrunedStartNetwork::<D>::start().await?;
        // Let the chain run an epoch past the data pruned height stamped below, so a recent
        // boundary lies above it.
        let stamp = 3 * PRUNED_START_EPOCH_HEIGHT + PRUNED_START_EPOCH_HEIGHT / 2;
        wait_until_block_height(
            &network.api_client,
            "status/block-height",
            stamp + PRUNED_START_EPOCH_HEIGHT,
        )
        .await;
        let (db_opt, db) = network.query_database(expected).await?;
        // Unless the database is brand new, stamp a data pruned height on it, as if the data
        // pruner had run before the loop started.
        let pruned = if stamp_pruned_height {
            D::prune_data_to(&db, stamp).await?;
            stamp
        } else {
            0
        };
        // `status/block-height` counts blocks, so the tip is one below it.
        let tip = network
            .api_client
            .get::<u64>("status/block-height")
            .send()
            .await?
            - 1;
        // The node reads the L1-finalized height when its state starts, so set it first.
        if expected == EmptyStateStart::RecentBoundary {
            let header: Header = network
                .api_client
                .get(&format!(
                    "availability/header/{PRUNED_START_L1_FINALIZED_HEIGHT}"
                ))
                .send()
                .await?;
            let contracts = network
                .network
                .contracts
                .as_ref()
                .context("the network deploys contracts")?;
            network
                .network
                .cfg
                .set_lc_contract_finalized_state(contracts, &header, &header)
                .await?;
        }
        let (_query_node, query_client) = network.start_query_node(db_opt).await;

        let deadline = Instant::now() + Duration::from_secs(180);
        let start = wait_for_state_start::<D>(&db, deadline).await?;
        let state_start = D::state_start_height(&db).await?;
        check_state_start(expected, start, state_start, pruned, tip)?;
        if expected == EmptyStateStart::RecentBoundary && !stamp_pruned_height {
            let (first_pruned, first_block) = D::data_heights(&db).await?;
            ensure!(
                first_pruned.is_some() && first_pruned == first_block.map(|height| height - 1),
                "a fresh pruned database marked {first_pruned:?} as pruned, but its first block \
                 is {first_block:?}"
            );
        }
        let past = start.max(pruned) + PRUNED_START_EPOCH_HEIGHT;
        wait_for_state_head_above::<D>(&db, past, start, deadline).await?;
        let lowest = D::lowest_block_tree_node(&db).await?;
        ensure!(
            lowest == start,
            "state below the start {start} was computed, from {lowest}"
        );

        wait_until_block_height(&network.api_client, "fee-state/block-height", past + 1).await;
        match expected {
            EmptyStateStart::RecentBoundary => {
                check_fee_state_from_start(&query_client, start, past, network.fee_recipient)
                    .await?
            },
            EmptyStateStart::Genesis => {
                let fee_state = format!("fee-state/{past}/{}", network.fee_recipient);
                assert_same_response(&network.api_client, &query_client, &fee_state).await?;
            },
        }
        if expected == EmptyStateStart::RecentBoundary {
            check_reward_trees_below_start(&network.api_client, &query_client, start).await?;
        }
        Ok(())
    }

    /// The epoch height of the network in [`test_state_loop_starts_on_pruned_data`].
    const PRUNED_START_EPOCH_HEIGHT: u64 = 10;

    /// The HotShot height the L1 light client has finalized when the query node of
    /// [`test_state_loop_starts_on_pruned_data`] starts from a boundary: in the second epoch, so
    /// reward proofs go at the first boundary, which lies below the start, and more than 5 epochs
    /// below it when the start is above 60.
    const PRUNED_START_L1_FINALIZED_HEIGHT: u64 =
        PRUNED_START_EPOCH_HEIGHT + PRUNED_START_EPOCH_HEIGHT / 2;

    /// Check that a query node whose state started from the boundary `start` serves, through
    /// `actual`, the reward trees it needs to store reward proofs for the L1-finalized height
    /// [`PRUNED_START_L1_FINALIZED_HEIGHT`]: the same as node 0 (`expected`) serves at each
    /// boundary from the finalized one up to `start`, and none below.
    async fn check_reward_trees_below_start(
        expected: &Client<ClientErr, StaticVersion<0, 1>>,
        actual: &Client<ClientErr, StaticVersion<0, 1>>,
        start: u64,
    ) -> anyhow::Result<()> {
        let epoch = PRUNED_START_EPOCH_HEIGHT;
        let proof_boundary = l1_finalized_proof_boundary(PRUNED_START_L1_FINALIZED_HEIGHT, epoch);
        let context = || {
            format!(
                "L1-finalized height {PRUNED_START_L1_FINALIZED_HEIGHT}, its boundary \
                 {proof_boundary}, state start {start}"
            )
        };
        // The tree at `start` is the snapshot's, fetched from node 0, so the trees of the two
        // nodes compare equal byte for byte.
        check_same_reward_tree(expected, actual, start)
            .await
            .with_context(|| format!("setup: the snapshot's reward tree, {}", context()))?;
        let needed = (proof_boundary..start)
            .step_by(epoch as usize)
            .collect::<Vec<_>>();
        for &height in &needed {
            check_same_reward_tree(expected, actual, height)
                .await
                .with_context(context)?;
        }
        for height in (epoch..proof_boundary).step_by(epoch as usize) {
            check_no_reward_tree(actual, height)
                .await
                .with_context(context)?;
        }
        Ok(())
    }

    /// The boundary whose reward tree a node needs to store reward proofs when the L1 light client
    /// has finalized `finalized`: the newest epoch boundary at or below it.
    fn l1_finalized_proof_boundary(finalized: u64, epoch_height: u64) -> u64 {
        if hotshot_types::utils::is_last_block(finalized, epoch_height) {
            finalized
        } else {
            (epoch_from_block_number(finalized, epoch_height) - 1) * epoch_height
        }
    }

    /// The route that serves a node's reward tree at `height` from its own storage.
    fn reward_tree_path(height: u64) -> String {
        espresso_api::routes::v1::reward_merkle_tree_v2(height)
    }

    /// Check that `actual` serves the same reward tree at `height` as `expected`, node 0.
    async fn check_same_reward_tree(
        expected: &Client<ClientErr, StaticVersion<0, 1>>,
        actual: &Client<ClientErr, StaticVersion<0, 1>>,
        height: u64,
    ) -> anyhow::Result<()> {
        let path = reward_tree_path(height);
        let expected = expected
            .get::<Vec<u8>>(&path)
            .send()
            .await
            .with_context(|| format!("setup: node 0 has no reward tree at {height}"))?;
        match actual.get::<Vec<u8>>(&path).send().await {
            Ok(actual) => ensure!(
                actual == expected,
                "the query node's reward tree at {height} differs from node 0's"
            ),
            Err(err) => bail!(
                "the query node has no reward tree at {height}: {path} answered {}",
                err.status
            ),
        }
        Ok(())
    }

    /// Check that `client` has no reward tree at `height`.
    async fn check_no_reward_tree(
        client: &Client<ClientErr, StaticVersion<0, 1>>,
        height: u64,
    ) -> anyhow::Result<()> {
        let path = reward_tree_path(height);
        let answer = client
            .get::<Vec<u8>>(&path)
            .send()
            .await
            .map(|_| ())
            .map_err(|err| err.status);
        ensure!(
            answer == Err(StatusCode::NOT_FOUND),
            "the query node has a reward tree at {height}, which it should not: {path} answered \
             {answer:?}"
        );
        Ok(())
    }

    /// The network of [`test_state_loop_starts_on_pruned_data`]. Node 0 is the API node, the only
    /// peer the query node fetches the snapshot, leaves and accounts from. Node 1 is shut down, to
    /// come back as the query node on its own database, with no query data.
    struct PrunedStartNetwork<D: TestableSqlDataSource> {
        network: TestNetwork<D::Options, 5>,
        storage: Vec<D::Storage>,
        /// Node 1's consensus persistence.
        persistence: D::Options,
        api_url: Url,
        api_client: Client<ClientErr, StaticVersion<0, 1>>,
        genesis_state: ValidatedState,
        fee_recipient: FeeAccount,
    }

    impl<D: TestableSqlDataSource> PrunedStartNetwork<D> {
        async fn start() -> anyhow::Result<Self> {
            let storage = join_all((0..5).map(|_| D::create_storage())).await;
            let persistence: [_; 5] = storage
                .iter()
                .map(D::persistence_options)
                .collect::<Vec<_>>()
                .try_into()
                .unwrap();
            let api_port = reserve_tcp_port().expect("OS should have ephemeral ports available");
            let api_url: Url = format!("http://localhost:{api_port}").parse().unwrap();
            let config = TestNetworkConfigBuilder::with_num_nodes()
                .api_config(D::options(
                    &storage[0],
                    Options::with_port(api_port).catchup(Default::default()),
                ))
                .network_config(
                    TestConfigBuilder::default()
                        .epoch_height(PRUNED_START_EPOCH_HEIGHT)
                        .build(),
                )
                .persistences(persistence.clone())
                .catchups(std::array::from_fn(|_| api_state_peers(&api_url)))
                .pos_hook(
                    DelegationConfig::MultipleDelegators,
                    StakeTableContractVersion::V3,
                    TEST_UPGRADE,
                )
                .await?
                .build();
            let genesis_state = config.states()[0].clone();
            let fee_recipient = genesis_state
                .chain_config
                .resolve()
                .context("genesis chain config")?
                .fee_recipient;
            let mut network = TestNetwork::new(config, TEST_UPGRADE).await;
            network.peers[0].shut_down().await;
            network.peers.remove(0);
            let api_client = Client::new(api_url.clone());
            assert!(api_client.connect(Some(Duration::from_secs(60))).await);
            Ok(Self {
                network,
                storage,
                persistence: persistence[1].clone(),
                api_url,
                api_client,
                genesis_state,
                fee_recipient,
            })
        }

        /// The options of node 1's database, with pruning on when `expected` is a recent boundary,
        /// and a connection to it.
        async fn query_database(
            &self,
            expected: EmptyStateStart,
        ) -> anyhow::Result<(persistence::sql::Options, D::SqlStorage)> {
            // When pruning is on, the pruner never runs within the test.
            const RETENTION: &str = "1000000s";
            let mut db_opt = D::tmp_options(&self.storage[1]);
            db_opt.prune = expected == EmptyStateStart::RecentBoundary;
            db_opt.pruning = <persistence::sql::PruningOptions as clap::Parser>::parse_from([
                "pruning",
                "--target-retention",
                RETENTION,
                "--state-target-retention",
                RETENTION,
                "--interval",
                "3600s",
            ]);
            let db = D::connect(&db_opt, StorageConnectionType::Query).await?;
            Ok((db_opt, db))
        }

        /// Start node 1 as a query node on `db_opt`, and a client for its API.
        async fn start_query_node(
            &self,
            db_opt: persistence::sql::Options,
        ) -> (
            SequencerContext<<D::Options as PersistenceOptions>::Persistence>,
            Client<ClientErr, StaticVersion<0, 1>>,
        ) {
            let query_port = reserve_tcp_port().expect("OS should have ephemeral ports available");
            let query_node = serve_query_node(
                self.network.cfg.clone(),
                self.genesis_state.clone(),
                self.persistence.clone(),
                db_opt,
                Options::with_port(query_port),
                vec![self.api_url.clone()],
                self.api_url.clone(),
            )
            .await;
            let query_client =
                Client::new(format!("http://localhost:{query_port}").parse().unwrap());
            (query_node, query_client)
        }
    }

    /// Start node 1 of the network `cfg` as a query node on `db_opt`. It serves the API `api`, plus
    /// the query module. Its availability fetcher asks `availability_peers`, and its state catchup
    /// the API node at `api_url` alone.
    async fn serve_query_node<const N: usize, P: PersistenceOptions>(
        cfg: TestConfig<N>,
        genesis_state: ValidatedState,
        node_persistence: P,
        db_opt: persistence::sql::Options,
        api: Options,
        availability_peers: Vec<Url>,
        api_url: Url,
    ) -> SequencerContext<P::Persistence> {
        let opt = api.query_sql(
            Query {
                peers: availability_peers,
                ..Default::default()
            },
            db_opt,
        );
        let state_peers = api_state_peers(&api_url);
        let query_node = opt
            .serve(move |metrics, consumer, storage, _| {
                async move {
                    Ok(cfg
                        .init_node(
                            1,
                            genesis_state,
                            node_persistence,
                            Some(state_peers),
                            storage,
                            &*metrics,
                            STAKE_TABLE_CAPACITY_FOR_TEST,
                            consumer,
                            TEST_UPGRADE,
                            Default::default(),
                        )
                        .await)
                }
                .boxed()
            })
            .await
            .expect("query node should start");
        query_node.start_consensus().await;
        query_node
    }

    /// State peers that are just the API node at `api_url`.
    fn api_state_peers(api_url: &Url) -> StatePeers<StaticVersion<0, 1>> {
        StatePeers::from_urls(
            vec![api_url.clone()],
            Default::default(),
            Duration::from_secs(2),
            &NoMetrics,
        )
    }

    /// The height the state loop started from, once it has stored its first snapshot, which holds
    /// the lowest block tree nodes.
    async fn wait_for_state_start<D: TestableSqlDataSource>(
        db: &D::SqlStorage,
        deadline: Instant,
    ) -> anyhow::Result<u64> {
        while D::state_heights(db).await?.1 == 0 {
            ensure!(Instant::now() < deadline, "state loop did not start");
            sleep(Duration::from_millis(200)).await;
        }
        D::lowest_block_tree_node(db).await
    }

    /// Check that the state loop started where `expected` says, given the data pruned height and
    /// the tip when the query node started, and that it recorded a start from a boundary.
    fn check_state_start(
        expected: EmptyStateStart,
        start: u64,
        state_start: Option<u64>,
        pruned: u64,
        tip: u64,
    ) -> anyhow::Result<()> {
        let recorded = (expected == EmptyStateStart::RecentBoundary).then_some(start);
        ensure!(
            state_start == recorded,
            "the recorded state start is {state_start:?}, not {recorded:?}"
        );
        match expected {
            // The boundary is recent only if the node's first local block was the consensus tip,
            // not a lower block it filled in first.
            EmptyStateStart::RecentBoundary => ensure!(
                start > pruned
                    && start.is_multiple_of(PRUNED_START_EPOCH_HEIGHT)
                    && start + PRUNED_START_EPOCH_HEIGHT > tip,
                "state loop started at {start}, not at an epoch boundary above the data pruned \
                 height {pruned} and within an epoch of the tip {tip} when the node started"
            ),
            // The genesis tree has no blocks, so the first block tree nodes are at height 1.
            EmptyStateStart::Genesis => {
                ensure!(start == 1, "state loop started at {start}, not at genesis")
            },
        }
        Ok(())
    }

    async fn wait_for_state_head_above<D: TestableSqlDataSource>(
        db: &D::SqlStorage,
        past: u64,
        start: u64,
        deadline: Instant,
    ) -> anyhow::Result<()> {
        loop {
            let (_, head) = D::state_heights(db).await?;
            if head > past {
                return Ok(());
            }
            ensure!(
                Instant::now() < deadline,
                "state loop did not get past {past}: head {head}, started at {start}"
            );
            sleep(Duration::from_millis(200)).await;
        }
    }

    /// Check the fee state a node that started from the boundary `start` serves: the snapshot holds
    /// no fee account, and no block since has read one, so the state is missing at the boundary and
    /// at `past` above it, and pruned below it.
    async fn check_fee_state_from_start(
        client: &Client<ClientErr, StaticVersion<0, 1>>,
        start: u64,
        past: u64,
        account: FeeAccount,
    ) -> anyhow::Result<()> {
        for (height, status) in [
            (start, StatusCode::NOT_FOUND),
            (past, StatusCode::NOT_FOUND),
            (start - 1, StatusCode::GONE),
        ] {
            // The state query reads the header there, which the node may still be fetching.
            client
                .get::<serde_json::Value>(&format!("availability/header/{height}"))
                .send()
                .await?;
            let path = format!("fee-state/{height}/{account}");
            let answer = client
                .get::<serde_json::Value>(&path)
                .send()
                .await
                .map_err(|err| err.status);
            ensure!(
                answer == Err(status),
                "{path}: answered {answer:?}, not {status}"
            );
        }
        Ok(())
    }

    /// Forward connections on `port` to `target`, so a peer's URL is dead until this runs and
    /// reachable from then on.
    async fn forward_tcp(port: u16, target: u16) {
        let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
        loop {
            let (mut inbound, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut outbound = TcpStream::connect(("127.0.0.1", target)).await.unwrap();
                _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
            });
        }
    }

    #[apply(sql_data_sources)]
    async fn test_state_reconstruction<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        // This test verifies that a query node can successfully reconstruct its state
        // after being shut down from the database
        //
        // Steps:
        // 1. Start a test network with 5 nodes.
        // 2. Add a query node connected to the network.
        // 3. Let the network run until 3 epochs have passed.
        // 4. Shut down the query node.
        // 5. Attempt to reconstruct its state from storage using:
        //    - No fee/reward accounts
        //    - Only fee accounts
        //    - Only reward accounts
        //    - Both fee and reward accounts
        // 6. Assert that the reconstructed state is correct in all scenarios.

        const EPOCH_HEIGHT: u64 = 10;

        let network_config = TestConfigBuilder::default()
            .epoch_height(EPOCH_HEIGHT)
            .build();

        let api_port = reserve_tcp_port().expect("OS should have ephemeral ports available");

        tracing::info!("API PORT = {api_port}");
        const NUM_NODES: usize = 5;

        let (storage, persistence) = node_storage::<D, NUM_NODES>().await;

        let config = TestNetworkConfigBuilder::with_num_nodes()
            .api_config(D::options(&storage[0], Options::with_port(api_port)))
            .network_config(network_config)
            .persistences(persistence.clone())
            .build();
        let mut network = TestNetwork::new(config, TEST_UPGRADE).await;
        let state = network.genesis_state(0);
        // Remove peer 0 and restart it with the query module enabled.
        // Adding an additional node to the test network is not straight forward,
        // as the keys have already been initialized in the config above.
        // So, we remove this node and re-add it using the same index.
        // Await the shutdown so the node's cliquenet listener releases its
        // port before the replacement node binds the same address.
        network.peers[0].shut_down().await;
        network.peers.remove(0);

        let node_0_storage = &storage[1];
        let node_0_persistence = persistence[1].clone();
        let node_0_port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        tracing::info!("node_0_port {node_0_port}");
        let opt = Options::with_port(node_0_port).query_sql(
            Query {
                peers: vec![format!("http://localhost:{api_port}").parse().unwrap()],
                ..Query::test()
            },
            D::tmp_options(node_0_storage),
        );
        let node_0 = opt
            .clone()
            .serve(|metrics, consumer, storage, _| {
                let cfg = network.cfg.clone();
                let node_0_persistence = node_0_persistence.clone();
                let state = state.clone();
                async move {
                    Ok(cfg
                        .init_node(
                            1,
                            state,
                            node_0_persistence.clone(),
                            Some(StatePeers::<StaticVersion<0, 1>>::from_urls(
                                vec![format!("http://localhost:{api_port}").parse().unwrap()],
                                Default::default(),
                                Duration::from_secs(2),
                                &NoMetrics,
                            )),
                            storage,
                            &*metrics,
                            test_helpers::STAKE_TABLE_CAPACITY_FOR_TEST,
                            consumer,
                            TEST_UPGRADE,
                            Default::default(),
                        )
                        .await)
                }
                .boxed()
            })
            .await
            .unwrap();
        node_0.start_consensus().await;

        let mut events = network.peers[2].event_stream();
        // Wait until at least 3 epochs have passed
        wait_for_epochs(&mut events, EPOCH_HEIGHT, 3).await;

        let instance = node_0.node_state();
        // A node can decide a leaf before it has validated that leaf's state itself.
        let state = timeout(Duration::from_secs(60), async {
            loop {
                if let Some(state) = node_0.decided_state().await {
                    break state;
                }
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .context("node 0 never validated a decided state")?;
        let fee_accounts = state
            .fee_merkle_tree
            .clone()
            .into_iter()
            .map(|(acct, _)| acct)
            .collect::<Vec<_>>();
        let reward_accounts = state
            .reward_merkle_tree_v2
            .clone()
            .into_iter()
            .map(|(acct, _)| acct)
            .collect::<Vec<_>>();

        // At 0.6 a leaf can be decided before the next view's proposal arrives, and decided
        // proposals are pruned from consensus storage, so shut down only once an undecided
        // proposal is stored for `reconstruct_state` to reach.
        let persistence = node_0.persistence();
        timeout(Duration::from_secs(60), async {
            loop {
                let decided_view = node_0.decided_leaf().await.view_number();
                let proposals = persistence.load_quorum_proposals().await?;
                if proposals.keys().any(|view| *view > decided_view) {
                    break anyhow::Ok(());
                }
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .context("no undecided proposal was stored")??;

        tracing::warn!("shutting down node 0");
        node_0.shutdown_consensus().await;

        // The decide processor keeps pruning the proposals of decides that landed before the
        // shutdown, so wait for the stored set to settle before choosing one.
        let proposals = timeout(Duration::from_secs(30), async {
            let mut proposals = persistence.load_quorum_proposals().await?;
            loop {
                sleep(Duration::from_millis(500)).await;
                let now = persistence.load_quorum_proposals().await?;
                if now.keys().eq(proposals.keys()) {
                    break anyhow::Ok(now);
                }
                proposals = now;
            }
        })
        .await
        .context("stored proposals did not settle after the shutdown")??;
        let (to_view, proposal) = proposals
            .into_iter()
            .next()
            .expect("an undecided proposal survives the shutdown");
        let from_height = proposal.data.block_header().height() - 1;

        let client: Client<ClientErr, SequencerApiVersion> =
            Client::new(format!("http://localhost:{node_0_port}").parse().unwrap());
        client.connect(Some(Duration::from_secs(10))).await;
        wait_until_block_height(&client, "node/block-height", from_height + 1).await;
        // `reconstruct_state` loads accounts from the merklized state at `from_height`, which a
        // separate loop writes after the block is indexed.
        wait_until_block_height(&client, "fee-state/block-height", from_height).await;

        let ds = D::connect(
            &D::tmp_options(node_0_storage),
            StorageConnectionType::Sequencer,
        )
        .await
        .unwrap();

        let (state, leaf) = D::reconstruct_state(&ds, &instance, from_height, to_view, &[], &[])
            .await
            .unwrap();
        assert_eq!(leaf.view_number(), to_view);
        assert!(
            state
                .block_merkle_tree
                .lookup(from_height)
                .expect_ok()
                .is_ok(),
            "inconsistent block merkle tree"
        );

        // Reconstruct fee state
        let (state, leaf) =
            D::reconstruct_state(&ds, &instance, from_height, to_view, &fee_accounts, &[])
                .await
                .unwrap();

        assert_eq!(leaf.view_number(), to_view);
        assert!(
            state
                .block_merkle_tree
                .lookup(from_height)
                .expect_ok()
                .is_ok(),
            "inconsistent block merkle tree"
        );

        for account in &fee_accounts {
            state.fee_merkle_tree.lookup(account).expect_ok().unwrap();
        }

        // Reconstruct reward state

        let (state, leaf) =
            D::reconstruct_state(&ds, &instance, from_height, to_view, &[], &reward_accounts)
                .await
                .unwrap();

        for account in &reward_accounts {
            state
                .reward_merkle_tree_v2
                .lookup(account)
                .expect_ok()
                .unwrap();
        }

        assert_eq!(leaf.view_number(), to_view);
        assert!(
            state
                .block_merkle_tree
                .lookup(from_height)
                .expect_ok()
                .is_ok(),
            "inconsistent block merkle tree"
        );
        // Reconstruct reward and fee state

        let (state, leaf) = D::reconstruct_state(
            &ds,
            &instance,
            from_height,
            to_view,
            &fee_accounts,
            &reward_accounts,
        )
        .await
        .unwrap();

        assert!(
            state
                .block_merkle_tree
                .lookup(from_height)
                .expect_ok()
                .is_ok(),
            "inconsistent block merkle tree"
        );
        assert_eq!(leaf.view_number(), to_view);

        for account in &reward_accounts {
            state
                .reward_merkle_tree_v2
                .lookup(account)
                .expect_ok()
                .unwrap();
        }

        for account in &fee_accounts {
            state.fee_merkle_tree.lookup(account).expect_ok().unwrap();
        }

        Ok(())
    }

    #[apply(sql_data_sources)]
    async fn test_block_reward_api<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        let epoch_height = 10;

        let network_config = TestConfigBuilder::default()
            .epoch_height(epoch_height)
            .build();

        let api_port = reserve_tcp_port().expect("OS should have ephemeral ports available");

        const NUM_NODES: usize = 1;
        // Initialize nodes.
        let (storage, persistence) = node_storage::<D, NUM_NODES>().await;

        let config = TestNetworkConfigBuilder::with_num_nodes()
            .api_config(D::options(&storage[0], Options::with_port(api_port)))
            .network_config(network_config.clone())
            .persistences(persistence.clone())
            .pos_hook(
                DelegationConfig::VariableAmounts,
                StakeTableContractVersion::V3,
                TEST_UPGRADE,
            )
            .await
            .unwrap()
            .build();

        let network = TestNetwork::new(config, TEST_UPGRADE).await;
        let mut events = network.server.event_stream();
        let client: Client<ClientErr, SequencerApiVersion> =
            Client::new(format!("http://localhost:{api_port}").parse().unwrap());

        let _blocks = client
            .socket("availability/stream/blocks/0")
            .subscribe::<BlockQueryData<SeqTypes>>()
            .await
            .unwrap()
            .take(3)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();

        let block_reward = client
            .get::<Option<RewardAmount>>("node/block-reward")
            .send()
            .await
            .expect("failed to get block reward")
            .expect("block reward is None");
        tracing::info!("block_reward={block_reward:?}");

        assert!(block_reward.0 > U256::ZERO);

        let v2_block_reward: serde_json::Value = client
            .get("v2/node/block-reward")
            .send()
            .await
            .expect("failed to get v2 block reward");
        assert_eq!(
            v2_block_reward,
            serde_json::json!({"amount": block_reward.0.to_string()})
        );

        // An epoch the chain has not reached has no committee and so no reward, which is what
        // makes this the probe that `epoch` reaches the per-epoch lookup at all: dropping the
        // parameter falls back to the fixed reward asserted above, and that is not empty.
        const UNREACHED_EPOCH: u64 = 1_000_000;
        let v1_epoch_reward = client
            .get::<Option<RewardAmount>>(&format!("node/block-reward/epoch/{UNREACHED_EPOCH}"))
            .send()
            .await
            .expect("failed to get v1 block reward for epoch");
        assert!(v1_epoch_reward.is_none(), "{v1_epoch_reward:?}");
        let v2_epoch_reward: serde_json::Value = client
            .get(&format!("v2/node/block-reward?epoch={UNREACHED_EPOCH}"))
            .send()
            .await
            .expect("failed to get v2 block reward for epoch");
        assert_eq!(v2_epoch_reward, serde_json::json!({}));

        // This is the only harness that registers validators, so it is the only place the
        // validator and participation mappings meet real data.
        let (epoch, _) =
            wait_for_committee(&client, &mut events, epoch_height, 1, 5, |validators| {
                !validators.is_empty()
            })
            .await;
        let v1_validators: serde_json::Value = client
            .get(&format!("node/validators/{epoch}"))
            .send()
            .await
            .expect("failed to get v1 validators");
        let v1_validators = v1_validators.as_object().expect("a map of validators");
        assert!(!v1_validators.is_empty());
        let v2_validators: espresso_api::proto::ValidatorsResponse = client
            .get(&format!("v2/node/validators?epoch={epoch}"))
            .send()
            .await
            .expect("failed to get v2 validators");
        assert_eq!(v2_validators.validators.len(), v1_validators.len());
        for v2 in &v2_validators.validators {
            // v1 keys each validator by the account the entry itself carries.
            let v1 = &v1_validators[&v2.account];
            assert_eq!(v2.stake, v1["stake"].as_str().unwrap());
            assert_eq!(v2.commission, v1["commission"].as_u64().unwrap() as u32);
            assert_eq!(v2.authenticated, v1["authenticated"].as_bool().unwrap());
            assert_eq!(
                v2.stake_table_key.as_ref().map(|key| key.key.as_str()),
                v1["stake_table_key"].as_str()
            );
            assert_eq!(
                v2.state_ver_key.as_ref().map(|key| key.key.as_str()),
                v1["state_ver_key"].as_str()
            );
            let v1_delegators = v1["delegators"].as_object().unwrap();
            assert_eq!(v2.delegators.len(), v1_delegators.len());
            for delegator in &v2.delegators {
                assert_eq!(
                    delegator.amount,
                    v1_delegators[&delegator.account].as_str().unwrap()
                );
            }
        }

        // The stake table names the account of each validator, where the validator records are the
        // only place v1 has it.
        let account_of: HashMap<&str, &str> = v2_validators
            .validators
            .iter()
            .map(|validator| {
                let key = validator.stake_table_key.as_ref().unwrap();
                (key.key.as_str(), validator.account.as_str())
            })
            .collect();
        let v2_table: espresso_api::proto::StakeTableResponse = client
            .get(&format!("v2/node/stake-table?epoch={epoch}"))
            .send()
            .await
            .expect("failed to get the v2 stake table");
        assert_eq!(v2_table.stake_table.len(), account_of.len());
        for peer in &v2_table.stake_table {
            let entry = peer.stake_table_entry.as_ref().unwrap();
            let key = entry.consensus_key.as_ref().unwrap().key.as_str();
            assert_eq!(peer.account.as_deref(), Some(account_of[key]));
        }
        // The first epoch runs on the configured stake table, which names no account.
        let v2_configured: espresso_api::proto::StakeTableResponse = client
            .get("v2/node/stake-table?epoch=1")
            .send()
            .await
            .expect("failed to get the v2 stake table of the first epoch");
        assert!(!v2_configured.stake_table.is_empty());
        for peer in &v2_configured.stake_table {
            assert_eq!(peer.account, None);
        }
        // v1 names the same accounts, beside the fields a peer always had.
        let v1_table: Vec<StakeTablePeer> = client
            .get(&format!("node/stake-table/{epoch}"))
            .send()
            .await
            .expect("failed to get the v1 stake table");
        assert_eq!(v1_table.len(), account_of.len());
        for peer in &v1_table {
            let key = peer.peer.stake_table_entry.stake_key.to_string();
            let account = peer.account.map(|account| format!("{account:#x}"));
            assert_eq!(account.as_deref(), Some(account_of[key.as_str()]));
        }
        let v1_configured: Vec<StakeTablePeer> = client
            .get("node/stake-table/1")
            .send()
            .await
            .expect("failed to get the v1 stake table of the first epoch");
        assert!(!v1_configured.is_empty());
        for peer in &v1_configured {
            assert_eq!(peer.account, None);
        }

        let v1_page: serde_json::Value = client
            .get(&format!("node/all-validators/{epoch}/0/1000"))
            .send()
            .await
            .expect("failed to get the v1 validator page");
        let v2_page: espresso_api::proto::ValidatorsResponse = client
            .get(&format!(
                "v2/node/all-validators?epoch={epoch}&offset=0&limit=1000"
            ))
            .send()
            .await
            .expect("failed to get the v2 validator page");
        let v1_page = v1_page.as_array().unwrap();
        assert!(!v1_page.is_empty());
        assert_eq!(
            v2_page
                .validators
                .iter()
                .map(|validator| validator.account.as_str())
                .collect::<Vec<_>>(),
            v1_page
                .iter()
                .map(|validator| validator["account"].as_str().unwrap())
                .collect::<Vec<_>>()
        );

        // Walking one row at a time is what pins `offset` against `limit`: transposed, the page
        // never moves. Only reachable with more than one registered validator.
        for (offset, v1_row) in v1_page.iter().enumerate() {
            let v2_row: espresso_api::proto::ValidatorsResponse = client
                .get(&format!(
                    "v2/node/all-validators?epoch={epoch}&offset={offset}&limit=1"
                ))
                .send()
                .await
                .expect("failed to get a v2 validator row");
            assert_eq!(
                v2_row.validators.first().map(|v| v.account.as_str()),
                Some(v1_row["account"].as_str().unwrap()),
                "offset {offset}"
            );
        }

        // v1 refuses this as a bad request, so v2 must not report it as an internal error.
        let v1_err = client
            .get::<serde_json::Value>(&format!("node/all-validators/{epoch}/0/1001"))
            .send()
            .await
            .unwrap_err();
        let v2_err = client
            .get::<serde_json::Value>(&format!(
                "v2/node/all-validators?epoch={epoch}&offset=0&limit=1001"
            ))
            .send()
            .await
            .unwrap_err();
        assert_eq!(v1_err.status, StatusCode::BAD_REQUEST, "{v1_err}");
        assert_eq!(v2_err.status, v1_err.status, "{v2_err}");

        // Omitting a required parameter is refused rather than read as epoch or limit zero.
        for route in [
            "v2/node/validators",
            "v2/node/all-validators?epoch=1&offset=0",
            "v2/node/header-window?start_time=0",
        ] {
            let err = client
                .get::<serde_json::Value>(route)
                .send()
                .await
                .unwrap_err();
            assert_eq!(err.status, StatusCode::BAD_REQUEST, "{route}: {err}");
        }

        // Proposal participation is the arm the shorter test cannot reach, and comparing it here
        // catches a handler that delegates to the vote method instead.
        let v1_proposals: serde_json::Value = client
            .get("node/participation/proposal/current")
            .send()
            .await
            .expect("failed to get v1 proposal participation");
        let v2_proposals: espresso_api::proto::ParticipationResponse = client
            .get("v2/node/participation/proposal")
            .send()
            .await
            .expect("failed to get v2 proposal participation");
        let v1_proposals = v1_proposals.as_object().unwrap();
        assert_eq!(v2_proposals.participation.len(), v1_proposals.len());
        for entry in &v2_proposals.participation {
            let key = &entry.consensus_key.as_ref().unwrap().key;
            assert_eq!(entry.participation, v1_proposals[key].as_f64().unwrap());
            assert_eq!(entry.account.as_deref(), Some(account_of[key.as_str()]));
        }

        // An epoch has no vote participation until one of its views is decided.
        let mut attempts = 0;
        let v2_votes = loop {
            let votes: espresso_api::proto::ParticipationResponse = client
                .get(&format!("v2/node/participation/vote?epoch={epoch}"))
                .send()
                .await
                .expect("failed to get v2 vote participation");
            if !votes.participation.is_empty() {
                break votes;
            }
            attempts += 1;
            assert!(attempts < 30, "no vote participation in epoch {epoch}");
            sleep(Duration::from_secs(1)).await;
        };
        for entry in &v2_votes.participation {
            let key = entry.consensus_key.as_ref().unwrap().key.as_str();
            assert_eq!(entry.account.as_deref(), Some(account_of[key]));
        }

        Ok(())
    }

    /// `chain_id`: None = default (35353, non-mainnet), Some(1) = mainnet
    #[rstest]
    #[case(None)]
    #[case(Some(1u64))]
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_token_supply_api<D: TestableSqlDataSource>(
        #[values(PhantomData::<Postgres>, PhantomData::<Sqlite>)] _d: PhantomData<D>,
        #[case] chain_id: Option<u64>,
    ) -> anyhow::Result<()> {
        use alloy::primitives::utils::parse_ether;
        use espresso_types::v0_3::ChainConfig;

        let epoch_height = 10;
        let network_config = TestConfigBuilder::default()
            .epoch_height(epoch_height)
            .build();

        let api_port = reserve_tcp_port().expect("OS should have ephemeral ports available");

        const NUM_NODES: usize = 1;
        let (storage, persistence) = node_storage::<D, NUM_NODES>().await;

        // Use the real initial supply (3.59B tokens) so the unlock schedule
        // produces realistic locked/unlocked values in the supply calculations.
        let initial_supply_tokens = U256::from(3_590_000_000u64);
        let initial_supply_wei = parse_ether("3590000000").unwrap();

        let mut builder = TestNetworkConfigBuilder::with_num_nodes()
            .api_config(D::options(&storage[0], Options::with_port(api_port)))
            .network_config(network_config.clone())
            .persistences(persistence.clone())
            .initial_token_supply(initial_supply_tokens);

        // The stake table deploy in `pos_hook` keeps chain_id from state[0].
        if let Some(id) = chain_id {
            let state = ValidatedState {
                chain_config: ChainConfig {
                    chain_id: U256::from(id).into(),
                    ..Default::default()
                }
                .into(),
                ..Default::default()
            };
            builder = builder.states(std::array::from_fn(|_| state.clone()));
        }

        let config = builder
            .pos_hook(
                DelegationConfig::VariableAmounts,
                StakeTableContractVersion::V3,
                TEST_UPGRADE,
            )
            .await
            .unwrap()
            .build();

        let _network = TestNetwork::new(config, TEST_UPGRADE).await;
        let client: Client<ClientErr, SequencerApiVersion> =
            Client::new(format!("http://localhost:{api_port}").parse().unwrap());

        let _blocks = client
            .socket("availability/stream/blocks/0")
            .subscribe::<BlockQueryData<SeqTypes>>()
            .await
            .unwrap()
            .take(3)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();

        let minted: String = client
            .get("token/total-minted-supply")
            .send()
            .await
            .expect("total-minted-supply");
        let circ_eth: String = client
            .get("token/circulating-supply-ethereum")
            .send()
            .await
            .expect("circulating-supply-ethereum");
        let circulating: String = client
            .get("token/circulating-supply")
            .send()
            .await
            .expect("circulating-supply");
        tracing::info!(%minted, %circ_eth, %circulating);

        let minted = parse_ether(&minted)?;
        let circ_eth = parse_ether(&circ_eth)?;
        let circ = parse_ether(&circulating)?;

        assert_eq!(minted, initial_supply_wei);
        assert!(circ_eth <= minted);
        assert!(circ >= circ_eth);
        assert!(circ > U256::ZERO);

        if chain_id == Some(1) {
            // Proves the unlock schedule is hooked up: locked > 0 means
            // the mainnet code path ran. Vesting ends ~2032; delete after.
            assert!(circ_eth < minted);
        }

        Ok(())
    }

    #[apply(sql_data_sources)]
    async fn test_scanning_token_contract_initialized_event<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        use espresso_types::v0_3::ChainConfig;

        let blocks_per_epoch = 10;

        let network_config = TestConfigBuilder::<1>::default()
            .epoch_height(blocks_per_epoch)
            .build();

        let (genesis_state, genesis_stake) = light_client_genesis_from_stake_table(
            &network_config.hotshot_config().hotshot_stake_table(),
            STAKE_TABLE_CAPACITY_FOR_TEST,
        )
        .unwrap();

        let deployer = ProviderBuilder::new()
            .wallet(EthereumWallet::from(network_config.signer().clone()))
            .connect_http(network_config.l1_url().clone());

        let mut contracts = Contracts::new();
        let args = DeployerArgsBuilder::default()
            .deployer(deployer.clone())
            .rpc_url(network_config.l1_url().clone())
            .mock_light_client(true)
            .genesis_lc_state(genesis_state)
            .genesis_st_state(genesis_stake)
            .blocks_per_epoch(blocks_per_epoch)
            .epoch_start_block(1)
            .multisig_pauser(network_config.signer().address())
            .token_name("Espresso".to_string())
            .token_symbol("ESP".to_string())
            .initial_token_supply(U256::from(3590000000u64))
            .ops_timelock_delay(U256::from(0))
            .ops_timelock_admin(network_config.signer().address())
            .ops_timelock_proposers(vec![network_config.signer().address()])
            .ops_timelock_executors(vec![network_config.signer().address()])
            .safe_exit_timelock_delay(U256::from(0))
            .safe_exit_timelock_admin(network_config.signer().address())
            .safe_exit_timelock_proposers(vec![network_config.signer().address()])
            .safe_exit_timelock_executors(vec![network_config.signer().address()])
            .build()
            .unwrap();

        args.deploy_to_stake_table_v3(&mut contracts).await.unwrap();

        let st_addr = contracts
            .address(Contract::StakeTableProxy)
            .expect("StakeTableProxy deployed");

        let l1_url = network_config.l1_url().clone();

        let storage = D::create_storage().await;
        let mut opt = <D as TestableSequencerDataSource>::persistence_options(&storage);
        let persistence = opt.create().await.unwrap();

        let l1_client = L1ClientOptions {
            stake_table_update_interval: Duration::from_secs(7),
            l1_retry_delay: Duration::from_millis(10),
            l1_events_max_block_range: std::num::NonZeroU64::new(10000).unwrap(),
            ..Default::default()
        }
        .connect(vec![l1_url])
        .unwrap();
        l1_client.spawn_tasks().await;

        let fetcher = Fetcher::new(
            Arc::new(NullStateCatchup::default()),
            Arc::new(Mutex::new(persistence.clone())),
            l1_client.clone(),
            ChainConfig {
                stake_table_contract: Some(st_addr),
                base_fee: 0.into(),
                ..Default::default()
            },
        );

        let provider = l1_client.provider;
        let stake_table = StakeTableV3::new(st_addr, provider.clone());

        let stake_table_init_block = stake_table
            .initializedAtBlock()
            .block(BlockId::finalized())
            .call()
            .await?
            .to::<u64>();

        tracing::info!("stake table init block = {stake_table_init_block}");

        let token_address = stake_table
            .token()
            .block(BlockId::finalized())
            .call()
            .await
            .context("Failed to get token address")?;

        let token = EspToken::new(token_address, provider.clone());

        let init_log = fetcher
            .scan_token_contract_initialized_event_log(stake_table_init_block, token.clone())
            .await
            .unwrap();

        let init_block = init_log.block_number.context("missing block number")?;
        let init_tx_hash = init_log
            .transaction_hash
            .context("missing transaction hash")?;

        let transfer_logs = token
            .Transfer_filter()
            .from_block(init_block)
            .to_block(init_block)
            .query()
            .await
            .unwrap();

        let (mint_transfer, _) = transfer_logs
            .iter()
            .find(|(transfer, log)| {
                log.transaction_hash == Some(init_tx_hash) && transfer.from == Address::ZERO
            })
            .context("no mint transfer event in init tx")?;

        assert!(mint_transfer.value > U256::ZERO);

        Ok(())
    }

    #[apply(sql_data_sources)]
    async fn test_tx_metadata<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");

        let url = format!("http://localhost:{port}").parse().unwrap();
        let client: Client<ClientErr, StaticVersion<0, 1>> = Client::new(url);

        let storage = D::create_storage().await;
        let network_config = TestConfigBuilder::default().build();
        let config = TestNetworkConfigBuilder::default()
            .api_config(
                D::options(&storage, Options::with_port(port))
                    .submit(Default::default())
                    .explorer(Default::default()),
            )
            .network_config(network_config)
            .build();
        let network = TestNetwork::new(config, TEST_UPGRADE).await;
        let mut events = network.server.event_stream();

        client.connect(None).await;

        // Submit a few transactions in different namespaces.
        let namespace_counts = [(101, 1), (102, 2), (103, 3)];
        for (ns, count) in &namespace_counts {
            for i in 0..*count {
                let ns_id = NamespaceId::from(*ns as u64);
                let txn = Transaction::new(ns_id, vec![*ns, i]);
                client
                    .post::<()>("submit/submit")
                    .body_json(&txn)
                    .unwrap()
                    .send()
                    .await
                    .unwrap();
                let (block, _) = wait_for_decide_on_handle(&mut events, &txn).await;
                // The decide can reach us before the query service has the block's payload.
                client
                    .socket(&format!("availability/stream/blocks/{block}"))
                    .subscribe::<BlockQueryData<SeqTypes>>()
                    .await
                    .unwrap()
                    .next()
                    .await
                    .unwrap()
                    .unwrap();

                // Block summary should contain information about the namespace.
                let summary: BlockSummaryQueryData<SeqTypes> = client
                    .get(&format!("availability/block/summary/{block}"))
                    .send()
                    .await
                    .unwrap();
                let ns_info = summary.namespaces();
                assert_eq!(ns_info.len(), 1);
                assert_eq!(ns_info.keys().copied().collect::<Vec<_>>(), vec![ns_id]);
                assert_eq!(ns_info[&ns_id].num_transactions, 1);
                assert_eq!(ns_info[&ns_id].size, txn.size_in_block(true));
            }
        }

        // List transactions in each namespace.
        for (ns, count) in &namespace_counts {
            tracing::info!(ns, "list transactions in namespace");

            let ns_id = NamespaceId::from(*ns as u64);
            let summaries: TransactionSummariesResponse<SeqTypes> = client
                .get(&format!(
                    "explorer/transactions/latest/{count}/namespace/{ns_id}"
                ))
                .send()
                .await
                .unwrap();
            let txs = summaries.transaction_summaries;
            assert_eq!(txs.len(), *count as usize);

            // Check that transactions are listed in descending order.
            for i in 0..*count {
                let summary = &txs[i as usize];
                let expected = Transaction::new(ns_id, vec![*ns, count - i - 1]);
                assert_eq!(summary.rollups, vec![ns_id]);
                assert_eq!(summary.hash, expected.commit());
            }
        }
    }

    /// The v2 endpoints adapt the v1 handlers, so on one node both versions must report the same
    /// values, with v2's query parameters selecting what v1's path parameters do.
    #[apply(sql_data_sources)]
    async fn test_v2_api_agrees_with_v1<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");

        let url = format!("http://localhost:{port}").parse().unwrap();
        let client: Client<ClientErr, StaticVersion<0, 1>> = Client::new(url);

        // At 0.6 the query service gets decided payloads from the DA proposals in consensus
        // storage, and proactive fetching is off, so the nodes need real persistence.
        let (storage, persistence) = node_storage::<D, 5>().await;
        let network_config = TestConfigBuilder::default().build();
        let mut ds_opts = D::tmp_options(&storage[0]);
        ds_opts.disable_proactive_fetching = true;
        let config = TestNetworkConfigBuilder::default()
            .api_config(
                Options::with_port(port)
                    .query_sql(Default::default(), ds_opts)
                    .submit(Default::default())
                    .config(Default::default())
                    .explorer(Default::default()),
            )
            .network_config(network_config)
            .persistences(persistence)
            .build();

        let network = TestNetwork::new(config, TEST_UPGRADE).await;
        let mut events = network.server.event_stream();

        client.connect(None).await;

        let namespace_counts = [(101u8, 1u8), (102, 2)];
        let mut blocks = Vec::new();
        for (ns, count) in namespace_counts {
            for i in 0..count {
                let txn = Transaction::new(NamespaceId::from(u64::from(ns)), vec![ns, i]);
                client
                    .post::<()>("submit/submit")
                    .body_json(&txn)
                    .unwrap()
                    .send()
                    .await
                    .unwrap();
                let (block, _) = wait_for_decide_on_handle(&mut events, &txn).await;
                blocks.push(block);
            }
        }
        let first_block = blocks[0];
        let last_block = *blocks.last().unwrap();

        // The counts come from aggregates a background task fills in after each block is
        // stored, so wait for them to reach the last submitted transaction first. Nothing else
        // submits before the counts are compared, so they are stable from then on.
        let expected_total: u64 = namespace_counts
            .iter()
            .map(|(_, count)| u64::from(*count))
            .sum();
        let total = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let count: u64 = client.get("node/transactions/count").send().await.unwrap();
                if count >= expected_total {
                    return count;
                }
                sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .expect("transaction count never caught up");
        assert_eq!(total, expected_total);

        let v2_total: serde_json::Value = client
            .get("v2/node/transaction-count")
            .send()
            .await
            .unwrap();
        assert_eq!(
            v2_total,
            serde_json::json!({"count": expected_total.to_string()})
        );

        // Each range below leaves a transaction out, so the strict inequalities are what give the
        // comparisons teeth: a handler that dropped `from` or `to` would answer with the
        // chain-wide total instead, and only those assertions notice.
        let v1_through_first: u64 = client
            .get(&format!("node/transactions/count/{first_block}"))
            .send()
            .await
            .unwrap();
        assert!(
            v1_through_first < expected_total,
            "every transaction landed in one block {blocks:?}, so no range excludes one"
        );
        let v2_through_first: serde_json::Value = client
            .get(&format!("v2/node/transaction-count?to={first_block}"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            v2_through_first,
            serde_json::json!({"count": v1_through_first.to_string()})
        );

        let v1_last_only: u64 = client
            .get(&format!(
                "node/transactions/count/{last_block}/{last_block}"
            ))
            .send()
            .await
            .unwrap();
        assert!(v1_last_only < expected_total, "{blocks:?}");
        let v2_last_only: serde_json::Value = client
            .get(&format!(
                "v2/node/transaction-count?from={last_block}&to={last_block}"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(
            v2_last_only,
            serde_json::json!({"count": v1_last_only.to_string()})
        );

        let v1_total_size: u64 = client.get("node/payloads/size").send().await.unwrap();
        let v2_total_size: serde_json::Value =
            client.get("v2/node/payload-size").send().await.unwrap();
        assert_eq!(
            v2_total_size,
            serde_json::json!({"size": v1_total_size.to_string()})
        );

        let v1_block_size: u64 = client
            .get(&format!("node/payloads/size/{last_block}/{last_block}"))
            .send()
            .await
            .unwrap();
        assert!(v1_block_size < v1_total_size, "{blocks:?}");
        let v2_block_size: serde_json::Value = client
            .get(&format!(
                "v2/node/payload-size?from={last_block}&to={last_block}"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(
            v2_block_size,
            serde_json::json!({"size": v1_block_size.to_string()})
        );

        for (ns, count) in namespace_counts {
            let v1_count: u64 = client
                .get(&format!("node/transactions/count/namespace/{ns}"))
                .send()
                .await
                .unwrap();
            assert_eq!(v1_count, count as u64);
            let v2_count: serde_json::Value = client
                .get(&format!("v2/node/transaction-count?namespace={ns}"))
                .send()
                .await
                .unwrap();
            assert_eq!(v2_count, serde_json::json!({"count": v1_count.to_string()}));

            let v1_size: u64 = client
                .get(&format!("node/payloads/size/namespace/{ns}"))
                .send()
                .await
                .unwrap();
            let v2_size: serde_json::Value = client
                .get(&format!("v2/node/payload-size?namespace={ns}"))
                .send()
                .await
                .unwrap();
            assert_eq!(v2_size, serde_json::json!({"size": v1_size.to_string()}));
        }

        // The query service caches sync status for minutes, so a fresh node still reports its
        // startup snapshot here; what is checked is that v2 relays exactly what v1 reports.
        let v1_sync: hotshot_query_service::node::SyncStatusQueryData =
            client.get("node/sync-status").send().await.unwrap();
        let v2_sync: espresso_api::proto::SyncStatusResponse =
            client.get("v2/node/sync-status").send().await.unwrap();
        assert!(!v1_sync.blocks.ranges.is_empty(), "{v1_sync:?}");
        for (what, v1, v2) in [
            ("blocks", &v1_sync.blocks, v2_sync.blocks.unwrap()),
            ("leaves", &v1_sync.leaves, v2_sync.leaves.unwrap()),
            (
                "vid_common",
                &v1_sync.vid_common,
                v2_sync.vid_common.unwrap(),
            ),
        ] {
            assert!(!v1.ranges.is_empty(), "{what}: {v1:?}");
            assert_eq!(v2.missing, v1.missing as u64, "{what}");
            assert_eq!(v2.ranges.len(), v1.ranges.len(), "{what}");
            for (v1, v2) in v1.ranges.iter().zip(&v2.ranges) {
                assert_eq!((v2.start, v2.end), (v1.start as u64, v1.end as u64));
                let expected = match v1.status {
                    hotshot_query_service::node::SyncStatus::Present => {
                        espresso_api::proto::SyncStatus::Present
                    },
                    hotshot_query_service::node::SyncStatus::Missing => {
                        espresso_api::proto::SyncStatus::Missing
                    },
                    hotshot_query_service::node::SyncStatus::Pruned => {
                        espresso_api::proto::SyncStatus::Pruned
                    },
                };
                assert_eq!(v2.status(), expected);
            }
        }
        assert_eq!(
            v2_sync.pruned_height,
            v1_sync.pruned_height.map(|height| height as u64)
        );

        let v1_limits: serde_json::Value = client.get("node/limits").send().await.unwrap();
        let v2_limits: espresso_api::proto::NodeLimitsResponse =
            client.get("v2/node/limits").send().await.unwrap();
        assert_eq!(
            v2_limits.window_limit,
            v1_limits["window_limit"].as_u64().unwrap()
        );

        for (v1_route, v2_route) in [("node/stake-table/current", "v2/node/stake-table")] {
            let v1_table: serde_json::Value = client.get(v1_route).send().await.unwrap();
            let v2_table: espresso_api::proto::StakeTableResponse =
                client.get(v2_route).send().await.unwrap();
            assert_eq!(v2_table.epoch, v1_table["epoch"].as_u64());
            let v1_peers = v1_table["stake_table"].as_array().unwrap();
            assert!(!v1_peers.is_empty(), "{v1_table}");
            assert_eq!(v2_table.stake_table.len(), v1_peers.len());
            for (v1_peer, v2_peer) in v1_peers.iter().zip(&v2_table.stake_table) {
                let v1_entry = &v1_peer["stake_table_entry"];
                let v2_entry = v2_peer.stake_table_entry.as_ref().unwrap();
                #[expect(deprecated, reason = "a BLS epoch still serves the BLS-typed key")]
                let stake_key = &v2_entry.stake_key;
                assert_eq!(
                    stake_key.as_ref().unwrap().key,
                    v1_entry["stake_key"].as_str().unwrap()
                );
                assert_eq!(
                    v2_entry.consensus_key.as_ref().unwrap().key,
                    v1_entry["stake_key"].as_str().unwrap()
                );
                assert_eq!(
                    v2_entry.stake_amount,
                    v1_entry["stake_amount"].as_str().unwrap()
                );
                assert_eq!(
                    v2_peer.state_ver_key.as_ref().unwrap().key,
                    v1_peer["state_ver_key"].as_str().unwrap()
                );
                assert_eq!(v2_peer.account.as_deref(), v1_peer["account"].as_str());
                match (&v2_peer.connect_info, v1_peer["connect_info"].as_object()) {
                    (Some(v2_info), Some(v1_info)) => {
                        assert_eq!(v2_info.p2p_addr, v1_info["p2p_addr"].as_str().unwrap());
                        let v1_key = bs58::decode(v1_info["x25519_key"].as_str().unwrap())
                            .into_vec()
                            .unwrap();
                        assert_eq!(
                            v2_info.x25519_key.parse::<x25519::PublicKey>().unwrap(),
                            x25519::PublicKey::try_from(&v1_key[..]).unwrap()
                        );
                    },
                    (None, None) => {},
                    (v2_info, v1_info) => panic!("{v2_info:?} against {v1_info:?}"),
                }
            }
        }

        // An epoch this network never reaches, so only the status is comparable.
        let v1_err = client
            .get::<serde_json::Value>("node/stake-table/1000000")
            .send()
            .await
            .unwrap_err();
        let v2_err = client
            .get::<serde_json::Value>("v2/node/stake-table?epoch=1000000")
            .send()
            .await
            .unwrap_err();
        assert_eq!(v2_err.status, v1_err.status);

        // The signer covers only the newest leaf of each decide and runs behind the query
        // storage, so search back from the tip for a height v1 answers rather than naming one.
        let block_height: u64 = client.get("status/block-height").send().await.unwrap();
        let (height, v1_signature) = {
            let mut found = None;
            for height in (1..block_height).rev().take(50) {
                // As raw JSON, so the v2 strings are compared against the bytes v1 serves rather
                // than against a `Display` impl that could disagree with its own serde.
                match client
                    .get::<serde_json::Value>(&format!("state-signature/block/{height}"))
                    .send()
                    .await
                {
                    Ok(body) => {
                        found = Some((height, body));
                        break;
                    },
                    Err(err) if err.status == StatusCode::NOT_FOUND => {},
                    Err(err) => panic!("v1 state-signature/block/{height}: {err:?}"),
                }
            }
            found.expect("no recent block carries a state signature")
        };
        let v2_signature: espresso_api::proto::StateSignatureResponse = client
            .get(&format!("v2/state-signature/block?height={height}"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            v1_signature
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([
                "auth_root",
                "key",
                "next_stake",
                "signature",
                "state",
                "v2_signature",
            ]),
            "v1 grew a field `StateSignatureResponse` does not carry"
        );
        assert_eq!(v2_signature.key, v1_signature["key"].as_str().unwrap());
        assert_eq!(
            v2_signature.light_client_state,
            v1_signature["state"].as_str().unwrap()
        );
        assert_eq!(
            v2_signature.next_stake_table_state,
            v1_signature["next_stake"].as_str().unwrap()
        );
        assert_eq!(
            v2_signature.auth_root,
            v1_signature["auth_root"].as_str().unwrap()
        );
        assert_eq!(
            v2_signature.lcv3_signature,
            v1_signature["signature"].as_str().unwrap()
        );
        assert_eq!(
            v2_signature.lcv2_signature,
            v1_signature["v2_signature"].as_str().unwrap()
        );

        // The height is required rather than defaulted to the genesis block.
        let err = client
            .get::<serde_json::Value>("v2/state-signature/block")
            .send()
            .await
            .unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);

        // A height the node never signed is a 404 on both versions.
        let unsigned = block_height + 1000;
        let v1_err = client
            .get::<serde_json::Value>(&format!("state-signature/block/{unsigned}"))
            .send()
            .await
            .unwrap_err();
        let v2_err = client
            .get::<serde_json::Value>(&format!("v2/state-signature/block?height={unsigned}"))
            .send()
            .await
            .unwrap_err();
        assert_eq!(v1_err.status, StatusCode::NOT_FOUND);
        assert_eq!(v2_err.status, StatusCode::NOT_FOUND);

        // Waited on rather than just compared, so a handler that returns the commitment without
        // sequencing anything fails here.
        let submitted = Transaction::new(NamespaceId::from(103u64), vec![103, 0]);
        let accepted: espresso_api::proto::SubmitTransactionResponse = client
            .post("v2/submit/transaction")
            .body_json(&espresso_api::proto::SubmitTransactionRequest {
                namespace: Some(103),
                payload: Some(vec![103, 0]),
            })
            .unwrap()
            .send()
            .await
            .unwrap();
        assert_eq!(accepted.hash, submitted.commit().to_string());
        wait_for_decide_on_handle(&mut events, &submitted).await;

        let oversized = u64::from(network.server.node_state().chain_config.max_block_size) + 1;
        let oversized = vec![0u8; oversized as usize];
        let bad_submissions = [
            (
                "missing namespace",
                serde_json::json!({ "payload": "" }),
                espresso_api::proto::SubmitTransactionRequest {
                    namespace: None,
                    payload: Some(vec![]),
                },
            ),
            (
                "missing payload",
                serde_json::json!({ "namespace": 104 }),
                espresso_api::proto::SubmitTransactionRequest {
                    namespace: Some(104),
                    payload: None,
                },
            ),
            (
                "namespace above u32::MAX",
                serde_json::json!({ "namespace": 1u64 << 32, "payload": "" }),
                espresso_api::proto::SubmitTransactionRequest {
                    namespace: Some(1 << 32),
                    payload: Some(vec![]),
                },
            ),
            (
                "payload above max_block_size",
                serde_json::to_value(Transaction::new(
                    NamespaceId::from(104u64),
                    oversized.clone(),
                ))
                .unwrap(),
                espresso_api::proto::SubmitTransactionRequest {
                    namespace: Some(104),
                    payload: Some(oversized),
                },
            ),
        ];
        for (case, v1_body, v2_body) in bad_submissions {
            let v1_err = client
                .post::<serde_json::Value>("submit/submit")
                .body_json(&v1_body)
                .unwrap()
                .send()
                .await
                .unwrap_err();
            let v2_err = client
                .post::<serde_json::Value>("v2/submit/transaction")
                .body_json(&v2_body)
                .unwrap()
                .send()
                .await
                .unwrap_err();
            assert_eq!(v1_err.status, StatusCode::BAD_REQUEST, "v1, {case}");
            assert_eq!(v2_err.status, StatusCode::BAD_REQUEST, "v2, {case}");
        }

        // Every decided view moves these, so retry until a pair straddles no view.
        let (v1_votes, v2_votes) = {
            let mut attempts = 0;
            loop {
                let v1: serde_json::Value = client
                    .get("node/participation/vote/current")
                    .send()
                    .await
                    .unwrap();
                let v2: espresso_api::proto::ParticipationResponse = client
                    .get("v2/node/participation/vote")
                    .send()
                    .await
                    .unwrap();
                let v1: std::collections::BTreeMap<String, f64> = v1
                    .as_object()
                    .unwrap()
                    .iter()
                    .map(|(key, value)| (key.clone(), value.as_f64().unwrap()))
                    .collect();
                let v2_map: std::collections::BTreeMap<String, f64> = v2
                    .participation
                    .iter()
                    .map(|entry| {
                        (
                            entry.consensus_key.as_ref().unwrap().key.clone(),
                            entry.participation,
                        )
                    })
                    .collect();
                if v1 == v2_map {
                    break (v1, v2);
                }
                attempts += 1;
                assert!(attempts < 5, "v1 and v2 never agreed: {v1:?} vs {v2_map:?}");
            }
        };
        assert!(!v1_votes.is_empty());
        let keys: Vec<_> = v2_votes
            .participation
            .iter()
            .map(|entry| &entry.consensus_key.as_ref().unwrap().key)
            .collect();
        assert!(keys.windows(2).all(|pair| pair[0] <= pair[1]), "{keys:?}");

        let height_before: u64 = client.get("node/block-height").send().await.unwrap();
        let v2_height: espresso_api::proto::NodeBlockHeightResponse =
            client.get("v2/node/block-height").send().await.unwrap();
        let height_after: u64 = client.get("node/block-height").send().await.unwrap();
        assert!(
            (height_before..=height_after).contains(&v2_height.height),
            "{} outside {height_before}..={height_after}",
            v2_height.height
        );

        // End at a timestamp already passed, so blocks decided meanwhile fall outside the window.
        let tip: serde_json::Value = client
            .get("node/header/window/0/999999999999")
            .send()
            .await
            .unwrap();
        let end = tip["window"].as_array().unwrap().last().unwrap()["fields"]["timestamp"]
            .as_u64()
            .unwrap();
        assert!(end > 0, "{tip}");
        let v1_window: serde_json::Value = client
            .get(&format!("node/header/window/0/{end}"))
            .send()
            .await
            .unwrap();
        let v2_window: espresso_api::proto::HeaderWindowResponse = client
            .get(&format!("v2/node/header-window?start_time=0&end={end}"))
            .send()
            .await
            .unwrap();
        let v1_headers = v1_window["window"].as_array().unwrap();
        assert!(!v1_headers.is_empty(), "{v1_window}");
        assert_eq!(v2_window.window.len(), v1_headers.len());
        for (v1_header, v2_header) in v1_headers.iter().zip(&v2_window.window) {
            let v2_header = match v2_header.header.as_ref().unwrap() {
                espresso_api::proto::header_response::Header::V6(header) => header,
                other => panic!("this network runs 0.6, not {other:?}"),
            };
            // Versioned headers nest their fields under the version.
            let v1_header = &v1_header["fields"];
            assert_eq!(v2_header.height, v1_header["height"].as_u64().unwrap());
            assert_eq!(
                v2_header.payload_commitment,
                v1_header["payload_commitment"].as_str().unwrap()
            );
            assert_eq!(
                v2_header.builder_commitment,
                v1_header["builder_commitment"].as_str().unwrap()
            );
            assert_eq!(
                v2_header.block_merkle_tree_root,
                v1_header["block_merkle_tree_root"].as_str().unwrap()
            );
            assert_eq!(
                v2_header.fee_merkle_tree_root,
                v1_header["fee_merkle_tree_root"].as_str().unwrap()
            );
            assert_eq!(
                v2_header.timestamp,
                v1_header["timestamp"].as_u64().unwrap()
            );
            assert_eq!(
                v2_header.timestamp_millis,
                v1_header["timestamp_millis"].as_u64().unwrap()
            );
            assert_eq!(v2_header.l1_head, v1_header["l1_head"].as_u64().unwrap());
            assert_eq!(
                v2_header.reward_merkle_tree_root,
                v1_header["reward_merkle_tree_root"].as_str().unwrap()
            );
            assert_eq!(
                v2_header.total_reward_distributed,
                v1_header["total_reward_distributed"].as_str().unwrap()
            );
            let v2_fee = v2_header.fee_info.as_ref().unwrap();
            assert_eq!(
                v2_fee.account,
                v1_header["fee_info"]["account"].as_str().unwrap()
            );
            assert_eq!(
                v2_fee.amount,
                v1_header["fee_info"]["amount"].as_str().unwrap()
            );
            let v1_chain_config = &v1_header["chain_config"]["chain_config"]["Left"];
            let v2_chain_config = match v2_header
                .chain_config
                .as_ref()
                .unwrap()
                .chain_config
                .as_ref()
                .unwrap()
            {
                espresso_api::proto::resolvable_chain_config::ChainConfig::Full(config) => config,
                other => panic!("a test network header carries its config: {other:?}"),
            };
            assert_eq!(
                v2_chain_config.chain_id,
                v1_chain_config["chain_id"].as_str().unwrap()
            );
            assert_eq!(
                v2_chain_config.max_block_size.to_string(),
                v1_chain_config["max_block_size"].as_str().unwrap()
            );
            assert_eq!(
                v2_chain_config.base_fee,
                v1_chain_config["base_fee"].as_str().unwrap()
            );
            assert_eq!(
                v2_chain_config.fee_recipient,
                v1_chain_config["fee_recipient"].as_str().unwrap()
            );
            assert_eq!(
                v2_header.ns_table.as_ref().unwrap().bytes,
                base64::Engine::decode(
                    &base64::engine::general_purpose::STANDARD,
                    v1_header["ns_table"]["bytes"].as_str().unwrap()
                )
                .unwrap(),
            );
            assert_eq!(
                v2_header.l1_finalized.is_some(),
                !v1_header["l1_finalized"].is_null()
            );
            assert_eq!(
                v2_header.builder_signature.is_some(),
                !v1_header["builder_signature"].is_null()
            );
        }
        let v2_next = match v2_window.next.as_ref().unwrap().header.as_ref().unwrap() {
            espresso_api::proto::header_response::Header::V6(header) => header,
            other => panic!("this network runs 0.6, not {other:?}"),
        };
        assert_eq!(
            v2_next.height,
            v1_window["next"]["fields"]["height"].as_u64().unwrap()
        );
        // start_time=0 precedes every block, so like v1 the window has nothing before it.
        assert!(v1_window["prev"].is_null(), "{v1_window}");
        assert!(v2_window.prev.is_none());

        // The other two selectors name the window by its first block, and each must agree with
        // the v1 route it mirrors. Starting at block 1 also gives `prev` something to hold.
        let first: espresso_types::Header = serde_json::from_value(v1_headers[1].clone()).unwrap();
        assert_eq!(first.height(), 1);
        let first_hash = committable::Committable::commit(&first);
        let height = |header: &espresso_api::proto::HeaderResponse| match header.header.as_ref() {
            Some(espresso_api::proto::header_response::Header::V6(header)) => header.height,
            other => panic!("this network runs 0.6, not {other:?}"),
        };
        for (v1_route, v2_query) in [
            (
                format!("node/header/window/from/1/{end}"),
                format!("start_height=1&end={end}"),
            ),
            (
                format!("node/header/window/from/hash/{first_hash}/{end}"),
                format!("start_hash={first_hash}&end={end}"),
            ),
        ] {
            let v1_window: serde_json::Value = client.get(&v1_route).send().await.unwrap();
            let v2_window: espresso_api::proto::HeaderWindowResponse = client
                .get(&format!("v2/node/header-window?{v2_query}"))
                .send()
                .await
                .unwrap();
            assert_eq!(
                v1_window["prev"]["fields"]["height"].as_u64(),
                Some(0),
                "{v1_route}"
            );
            assert_eq!(
                v2_window.window.iter().map(height).collect::<Vec<_>>(),
                v1_window["window"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|header| header["fields"]["height"].as_u64().unwrap())
                    .collect::<Vec<_>>(),
                "{v2_query}"
            );
            assert_eq!(
                v2_window.prev.as_ref().map(height),
                v1_window["prev"]["fields"]["height"].as_u64(),
                "{v2_query}"
            );
            assert_eq!(
                v2_window.next.as_ref().map(height),
                v1_window["next"]["fields"]["height"].as_u64(),
                "{v2_query}"
            );
        }

        let v1_share: serde_json::Value = client.get("node/vid/share/1").send().await.unwrap();
        let v2_share: espresso_api::proto::VidShareResponse = client
            .get("v2/node/vid-share?height=1")
            .send()
            .await
            .unwrap();
        // 0.6 disperses with AvidmGf2, which v2 renders field for field from the share, so v2
        // must serve exactly the rendering of v1's share.
        let share: hotshot_types::data::VidShare =
            serde_json::from_value(v1_share.clone()).unwrap();
        assert!(
            matches!(share, hotshot_types::data::VidShare::V2(_)),
            "{v1_share}"
        );
        assert_eq!(
            v2_share,
            espresso_api::proto::VidShareResponse::try_from(&share).unwrap()
        );

        // hash and payload_hash select the share by its block's hashes, as v1's own routes do, so
        // block 1's share comes back either way.
        let payload_hash = first.payload_commitment();
        for (v1_route, v2_query) in [
            (
                format!("node/vid/share/hash/{first_hash}"),
                format!("hash={first_hash}"),
            ),
            (
                format!("node/vid/share/payload-hash/{payload_hash}"),
                format!("payload_hash={payload_hash}"),
            ),
        ] {
            let v1: serde_json::Value = client.get(&v1_route).send().await.unwrap();
            assert_eq!(v1, v1_share, "{v1_route}");
            let v2: espresso_api::proto::VidShareResponse = client
                .get(&format!("v2/node/vid-share?{v2_query}"))
                .send()
                .await
                .unwrap();
            assert_eq!(v2, v2_share, "{v2_query}");
        }

        // Naming the block by none or two of the selectors is refused, as is a hash that does
        // not parse; v1 has no route for the first two and answers the third with a 400.
        let v1_err = client
            .get::<serde_json::Value>("node/vid/share/hash/not-a-hash")
            .send()
            .await
            .unwrap_err();
        assert_eq!(v1_err.status, StatusCode::BAD_REQUEST, "{v1_err}");
        for query in [
            "v2/node/vid-share".to_string(),
            format!("v2/node/vid-share?height=1&hash={first_hash}"),
            "v2/node/vid-share?hash=not-a-hash".to_string(),
            format!("v2/node/header-window?end={end}"),
            format!("v2/node/header-window?start_time=0&start_height=1&end={end}"),
            format!("v2/node/header-window?start_hash=not-a-hash&end={end}"),
        ] {
            let err = client
                .get::<serde_json::Value>(&query)
                .send()
                .await
                .unwrap_err();
            assert_eq!(err.status, StatusCode::BAD_REQUEST, "{query}: {err}");
        }

        // Compared as raw JSON, so the rendered amounts and timestamps are checked against the
        // bytes v1 serves rather than against the `Display` impls v2 reuses. Each comparison names
        // its target by height, since the latest block moves with every decide.
        let strings = |value: &serde_json::Value| {
            value
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| entry.as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        let keys = |value: &serde_json::Value| {
            value
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect::<BTreeSet<_>>()
        };
        let key_set = |names: &[&str]| {
            names
                .iter()
                .map(|name| name.to_string())
                .collect::<BTreeSet<_>>()
        };

        let v1_block: serde_json::Value = client
            .get(&format!("explorer/block/{first_block}"))
            .send()
            .await
            .unwrap();
        let v2_block: espresso_api::proto::ExplorerBlockDetailResponse = client
            .get(&format!("v2/explorer/block?height={first_block}"))
            .send()
            .await
            .unwrap();
        let v1_block = &v1_block["block_detail"];
        let v2_block = v2_block.block_detail.unwrap();
        assert_eq!(
            keys(v1_block),
            key_set(&[
                "block_reward",
                "fee_recipient",
                "hash",
                "height",
                "num_transactions",
                "proposer_id",
                "size",
                "time",
            ]),
            "v1 grew a field `ExplorerBlockDetail` does not carry"
        );
        assert_eq!(v2_block.hash, v1_block["hash"].as_str().unwrap());
        assert_eq!(v2_block.height, v1_block["height"].as_u64().unwrap());
        assert_eq!(v2_block.time, v1_block["time"].as_str().unwrap());
        assert_eq!(
            v2_block.num_transactions,
            v1_block["num_transactions"].as_u64().unwrap()
        );
        assert_eq!(v2_block.num_transactions, 1);
        assert_eq!(v2_block.size, v1_block["size"].as_u64().unwrap());
        assert_eq!(v2_block.proposer_id, strings(&v1_block["proposer_id"]));
        assert_eq!(v2_block.fee_recipient, strings(&v1_block["fee_recipient"]));
        assert_eq!(v2_block.block_reward, strings(&v1_block["block_reward"]));
        let by_hash: espresso_api::proto::ExplorerBlockDetailResponse = client
            .get(&format!("v2/explorer/block?hash={}", v2_block.hash))
            .send()
            .await
            .unwrap();
        assert_eq!(by_hash.block_detail.as_ref(), Some(&v2_block));

        let assert_block_summary =
            |v1: &serde_json::Value, v2: &espresso_api::proto::ExplorerBlockSummary| {
                assert_eq!(
                    keys(v1),
                    key_set(&[
                        "hash",
                        "height",
                        "num_transactions",
                        "proposer_id",
                        "size",
                        "time",
                    ]),
                    "v1 grew a field `ExplorerBlockSummary` does not carry"
                );
                assert_eq!(v2.hash, v1["hash"].as_str().unwrap());
                assert_eq!(v2.height, v1["height"].as_u64().unwrap());
                assert_eq!(v2.proposer_id, strings(&v1["proposer_id"]));
                assert_eq!(
                    v2.num_transactions,
                    v1["num_transactions"].as_u64().unwrap()
                );
                assert_eq!(v2.size, v1["size"].as_u64().unwrap());
                assert_eq!(v2.time, v1["time"].as_str().unwrap());
            };
        let v1_blocks: serde_json::Value = client
            .get(&format!("explorer/blocks/{last_block}/3"))
            .send()
            .await
            .unwrap();
        let v2_blocks: espresso_api::proto::ExplorerBlockSummariesResponse = client
            .get(&format!("v2/explorer/blocks?height={last_block}&limit=3"))
            .send()
            .await
            .unwrap();
        let v1_blocks = v1_blocks["block_summaries"].as_array().unwrap();
        assert_eq!(v2_blocks.block_summaries.len(), v1_blocks.len());
        assert!(!v1_blocks.is_empty());
        for (v1, v2) in v1_blocks.iter().zip(&v2_blocks.block_summaries) {
            assert_block_summary(v1, v2);
        }

        let assert_transaction_summary =
            |v1: &serde_json::Value, v2: &espresso_api::proto::ExplorerTransactionSummary| {
                assert_eq!(
                    keys(v1),
                    key_set(&[
                        "hash",
                        "height",
                        "num_transactions",
                        "offset",
                        "rollups",
                        "time",
                    ]),
                    "v1 grew a field `ExplorerTransactionSummary` does not carry"
                );
                assert_eq!(v2.hash, v1["hash"].as_str().unwrap());
                assert_eq!(
                    v2.rollups,
                    v1["rollups"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|namespace| namespace.as_u64().unwrap())
                        .collect::<Vec<_>>()
                );
                assert_eq!(v2.height, v1["height"].as_u64().unwrap());
                assert_eq!(v2.offset, v1["offset"].as_u64().unwrap());
                assert_eq!(
                    v2.num_transactions,
                    v1["num_transactions"].as_u64().unwrap()
                );
                assert_eq!(v2.time, v1["time"].as_str().unwrap());
            };
        let mut newest_transaction = None;
        for (v1_path, v2_path) in [
            (
                format!("explorer/transactions/from/{last_block}/0/5"),
                format!("v2/explorer/transactions?height={last_block}&offset=0&limit=5"),
            ),
            (
                format!("explorer/transactions/from/{last_block}/0/5/namespace/102"),
                format!(
                    "v2/explorer/transactions?height={last_block}&offset=0&limit=5&namespace=102"
                ),
            ),
            (
                format!("explorer/transactions/from/{last_block}/0/5/block/{first_block}"),
                format!(
                    "v2/explorer/transactions?height={last_block}&offset=0&limit=5&\
                     block={first_block}"
                ),
            ),
        ] {
            let v1: serde_json::Value = client.get(&v1_path).send().await.unwrap();
            let v2: espresso_api::proto::ExplorerTransactionSummariesResponse =
                client.get(&v2_path).send().await.unwrap();
            let v1 = v1["transaction_summaries"].as_array().unwrap();
            assert_eq!(v2.transaction_summaries.len(), v1.len(), "{v2_path}");
            assert!(!v1.is_empty(), "{v1_path}");
            for (v1, v2) in v1.iter().zip(&v2.transaction_summaries) {
                assert_transaction_summary(v1, v2);
            }
            newest_transaction.get_or_insert(v2.transaction_summaries[0].clone());
        }

        let transaction = newest_transaction.unwrap();
        let v1_detail: serde_json::Value = client
            .get(&format!(
                "explorer/transaction/{}/{}",
                transaction.height, transaction.offset
            ))
            .send()
            .await
            .unwrap();
        let v2_detail: espresso_api::proto::ExplorerTransactionDetailResponse = client
            .get(&format!(
                "v2/explorer/transaction?height={}&offset={}",
                transaction.height, transaction.offset
            ))
            .send()
            .await
            .unwrap();
        let v1_detail = &v1_detail["transaction_detail"];
        let v1_details = &v1_detail["details"];
        let v2_details = v2_detail.details.as_ref().unwrap();
        assert_eq!(
            keys(v1_details),
            key_set(&[
                "block_confirmed",
                "fee_details",
                "hash",
                "height",
                "num_transactions",
                "offset",
                "sequencing_fees",
                "size",
                "time",
            ]),
            "v1 grew a field `ExplorerTransactionDetail` does not carry"
        );
        assert_eq!(v2_details.hash, transaction.hash);
        assert_eq!(v2_details.hash, v1_details["hash"].as_str().unwrap());
        assert_eq!(v2_details.height, v1_details["height"].as_u64().unwrap());
        assert_eq!(
            v2_details.block_confirmed,
            v1_details["block_confirmed"].as_bool().unwrap()
        );
        assert_eq!(v2_details.offset, v1_details["offset"].as_u64().unwrap());
        assert_eq!(
            v2_details.num_transactions,
            v1_details["num_transactions"].as_u64().unwrap()
        );
        assert_eq!(v2_details.size, v1_details["size"].as_u64().unwrap());
        assert_eq!(v2_details.time, v1_details["time"].as_str().unwrap());
        assert_eq!(
            v2_details.sequencing_fees,
            strings(&v1_details["sequencing_fees"])
        );
        assert_eq!(
            v2_details.fee_details.len(),
            v1_details["fee_details"].as_array().unwrap().len()
        );
        let v1_data: Vec<Transaction> = serde_json::from_value(v1_detail["data"].clone()).unwrap();
        assert!(!v1_data.is_empty());
        assert_eq!(
            v2_detail.data,
            v1_data
                .iter()
                .map(|transaction| espresso_api::proto::Transaction {
                    namespace: u64::from(transaction.namespace()),
                    payload: transaction.payload().to_vec(),
                })
                .collect::<Vec<_>>()
        );
        let by_hash: espresso_api::proto::ExplorerTransactionDetailResponse = client
            .get(&format!(
                "v2/explorer/transaction?hash={}",
                transaction.hash
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(by_hash, v2_detail);

        let v1_search: serde_json::Value = client
            .get(&format!("explorer/search/{}", transaction.hash))
            .send()
            .await
            .unwrap();
        let v2_search: espresso_api::proto::ExplorerSearchResponse = client
            .get(&format!("v2/explorer/search?query={}", transaction.hash))
            .send()
            .await
            .unwrap();
        let v1_found = v1_search["search_results"]["transactions"]
            .as_array()
            .unwrap();
        assert_eq!(v2_search.transactions.len(), v1_found.len());
        assert!(!v1_found.is_empty());
        for (v1, v2) in v1_found.iter().zip(&v2_search.transactions) {
            assert_transaction_summary(v1, v2);
        }

        // v1 serves the histograms as four parallel arrays, which v2 zips into one point per
        // block, so this proves the zip lines the four values up with the right height. The two
        // reads can straddle a decide, so only the heights both windows hold are compared.
        let v1_summary: serde_json::Value = client
            .get("explorer/explorer-summary")
            .send()
            .await
            .unwrap();
        let v2_summary: espresso_api::proto::ExplorerSummaryResponse =
            client.get("v2/explorer/summary").send().await.unwrap();
        let v1_histograms = &v1_summary["explorer_summary"]["histograms"];
        let v1_points: HashMap<u64, usize> = v1_histograms["block_heights"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(i, height)| (height.as_u64().unwrap(), i))
            .collect();
        let mut compared = 0;
        for point in &v2_summary.histograms {
            let Some(&i) = v1_points.get(&point.height) else {
                continue;
            };
            assert_eq!(point.block_time, v1_histograms["block_time"][i].as_f64());
            assert_eq!(point.block_size, v1_histograms["block_size"][i].as_u64());
            assert_eq!(
                point.block_transactions,
                v1_histograms["block_transactions"][i].as_u64().unwrap()
            );
            compared += 1;
        }
        assert!(compared > 0, "the two histogram windows share no height");

        // Two ways of naming the same thing cannot both be given, and half of a height/offset
        // pair is a mistake rather than a fallback to the latest transaction.
        for query in [
            "v2/explorer/block?height=1&hash=BLOCK~aa",
            "v2/explorer/transaction?height=1",
            "v2/explorer/transactions?limit=1&block=1&namespace=1",
            "v2/explorer/transactions?limit=1&namespace=4294967296",
            "v2/explorer/blocks",
            "v2/explorer/search",
        ] {
            let err = client
                .get::<serde_json::Value>(query)
                .send()
                .await
                .unwrap_err();
            assert_eq!(err.status, StatusCode::BAD_REQUEST, "{query}");
        }

        let missing_height = u64::from(u32::MAX);
        let foreign_tag = tagged_base64::TaggedBase64::new("FOO", &[0; 32]).unwrap();
        for (v1_path, v2_path, status) in [
            (
                format!("explorer/block/{missing_height}"),
                format!("v2/explorer/block?height={missing_height}"),
                StatusCode::NOT_FOUND,
            ),
            (
                format!("explorer/transaction/{missing_height}/0"),
                format!("v2/explorer/transaction?height={missing_height}&offset=0"),
                StatusCode::NOT_FOUND,
            ),
            (
                format!("explorer/transactions/from/1/{}/1", u64::MAX),
                format!(
                    "v2/explorer/transactions?height=1&offset={}&limit=1",
                    u64::MAX
                ),
                StatusCode::BAD_REQUEST,
            ),
            (
                format!("explorer/search/{foreign_tag}"),
                format!("v2/explorer/search?query={foreign_tag}"),
                StatusCode::BAD_REQUEST,
            ),
        ] {
            for path in [&v1_path, &v2_path] {
                let err = client
                    .get::<serde_json::Value>(path)
                    .send()
                    .await
                    .unwrap_err();
                assert_eq!(err.status, status, "{path}");
            }
        }
        let unknown_block = tagged_base64::TaggedBase64::new("BLOCK", &[0; 32]).unwrap();
        let v1_search: serde_json::Value = client
            .get(&format!("explorer/search/{unknown_block}"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            v1_search["search_results"]["blocks"],
            serde_json::json!([]),
            "an unknown block hash is an empty result, as an unknown transaction hash is"
        );
        let v2_search: espresso_api::proto::ExplorerSearchResponse = client
            .get(&format!("v2/explorer/search?query={unknown_block}"))
            .send()
            .await
            .unwrap();
        assert!(v2_search.blocks.is_empty());

        // A catching-up peer names state by its parent leaf's (height, view). The decided leaf's
        // state is always in memory, while the view after it may not have a proposal yet.
        let leaf = network.server.decided_leaf().await;
        let catchup_height = leaf.height();
        let catchup_view = leaf.view_number().u64();
        // The prefunded builder account, so the fee routes prove a presence. Its address has hex
        // letters, so lowercase and EIP-55 renderings differ.
        let account = format!(
            "{:x}",
            TestConfig::<5>::builder_key().fee_account().address()
        );
        let v1_account: crate::api::AccountQueryData = client
            .get(&format!(
                "catchup/{catchup_height}/{catchup_view}/account/{account}"
            ))
            .send()
            .await
            .unwrap();
        let v2_account: espresso_api::proto::FeeAccountProofResponse = client
            .get(&format!(
                "v2/catchup/fee-account?height={catchup_height}&view={catchup_view}&\
                 address=0x{account}"
            ))
            .send()
            .await
            .unwrap();
        // Compared as a value rather than a string, since v1 serves this `U256` as `0x` hex and
        // v2 as a decimal string.
        assert_eq!(
            v2_account.balance.parse::<U256>().unwrap(),
            v1_account.balance
        );
        assert_eq!(v2_account, v1_account.clone().into());
        let v2_proof = v2_account.proof.unwrap();
        assert_eq!(
            v2_proof.account,
            format!("0x{account}"),
            "the proof names the account in lowercase hex"
        );
        assert!(matches!(
            v2_proof.proof.unwrap().proof,
            Some(espresso_api::proto::fee_merkle_proof::Proof::Presence(_))
        ));

        // Some catchup routes may have nothing to serve this early in the chain, so a route both
        // versions refuse must at least refuse with the same status.
        fn both_or_same_status<A, B>(
            route: &str,
            v1: Result<A, ClientErr>,
            v2: Result<B, ClientErr>,
        ) -> Option<(A, B)> {
            match (v1, v2) {
                (Ok(v1), Ok(v2)) => Some((v1, v2)),
                (Err(v1), Err(v2)) => {
                    assert_eq!(v2.status, v1.status, "{route}");
                    None
                },
                (v1, v2) => panic!("{route}: v1 ok {}, v2 ok {}", v1.is_ok(), v2.is_ok()),
            }
        }

        let v1_frontier: crate::api::BlocksFrontier = client
            .get(&format!("catchup/{catchup_height}/{catchup_view}/blocks"))
            .send()
            .await
            .unwrap();
        let v2_frontier: espresso_api::proto::MerklePathResponse = client
            .get(&format!(
                "v2/catchup/blocks-frontier?height={catchup_height}&view={catchup_view}"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(
            v2_frontier,
            espresso_api::proto::MerklePathResponse::from(&v1_frontier)
        );

        // v2's bincode trees are decoded as their type and compared with v1's through serde.
        let accounts = vec![format!("0x{account}")];
        let v1: espresso_types::FeeMerkleTree = client
            .post(&format!("catchup/{catchup_height}/{catchup_view}/accounts"))
            .body_json(&accounts)
            .unwrap()
            .send()
            .await
            .unwrap();
        let v2: espresso_api::proto::FeeMerkleTreeResponse = client
            .post("v2/catchup/fee-accounts")
            .body_json(&espresso_api::proto::GetCatchupFeeAccountsRequest {
                height: Some(catchup_height),
                view: Some(catchup_view),
                addresses: accounts.clone(),
            })
            .unwrap()
            .send()
            .await
            .unwrap();
        let v2: espresso_types::FeeMerkleTree = bincode::deserialize(&v2.tree).unwrap();
        assert_eq!(
            serde_json::to_value(&v2).unwrap(),
            serde_json::to_value(&v1).unwrap()
        );
        let v1 = client
            .post::<espresso_types::v0_3::RewardMerkleTreeV1>(&format!(
                "catchup/{catchup_height}/{catchup_view}/reward-accounts"
            ))
            .body_json(&accounts)
            .unwrap()
            .send()
            .await;
        let v2 = client
            .post::<espresso_api::proto::RewardMerkleTreeV1Response>("v2/catchup/reward-accounts")
            .body_json(&espresso_api::proto::GetCatchupRewardAccountsRequest {
                height: Some(catchup_height),
                view: Some(catchup_view),
                addresses: accounts,
            })
            .unwrap()
            .send()
            .await;
        if let Some((v1, v2)) = both_or_same_status("reward-accounts", v1, v2) {
            let v2: espresso_types::v0_3::RewardMerkleTreeV1 =
                bincode::deserialize(&v2.tree).unwrap();
            assert_eq!(
                serde_json::to_value(&v2).unwrap(),
                serde_json::to_value(&v1).unwrap()
            );
        }

        let v1 = client
            .get::<espresso_types::v0_3::RewardAccountQueryDataV1>(&format!(
                "catchup/{catchup_height}/{catchup_view}/reward-account/{account}"
            ))
            .send()
            .await;
        let v2 = client
            .get::<espresso_api::proto::RewardAccountProofResponse>(&format!(
                "v2/catchup/reward-account?height={catchup_height}&view={catchup_view}&\
                 address=0x{account}"
            ))
            .send()
            .await;
        if let Some((v1, v2)) = both_or_same_status("reward-account", v1, v2) {
            assert_eq!(v2, v1.into());
        }

        let v1 = client
            .get::<espresso_types::v0_4::RewardAccountQueryDataV2>(&format!(
                "catchup/{catchup_height}/{catchup_view}/reward-account-v2/{account}"
            ))
            .send()
            .await;
        let v2 = client
            .get::<espresso_api::proto::RewardAccountProofResponse>(&format!(
                "v2/catchup/reward-account-v2?height={catchup_height}&view={catchup_view}&\
                 address=0x{account}"
            ))
            .send()
            .await;
        if let Some((v1, v2)) = both_or_same_status("reward-account-v2", v1, v2) {
            assert_eq!(v2, v1.into());
        }

        let v1 = client
            .get::<Vec<u8>>(&format!(
                "catchup/reward-merkle-tree-v2/{catchup_height}/{catchup_view}"
            ))
            .send()
            .await;
        let v2 = client
            .get::<espresso_api::proto::RewardMerkleTreeV2Response>(&format!(
                "v2/catchup/reward-merkle-tree-v2?height={catchup_height}&view={catchup_view}"
            ))
            .send()
            .await;
        if let Some((v1, v2)) = both_or_same_status("reward-merkle-tree-v2", v1, v2) {
            assert_eq!(v2.tree, v1);
        }

        let v1_chain: Vec<espresso_types::Leaf2> = client
            .get(&format!("catchup/{catchup_height}/leafchain"))
            .send()
            .await
            .unwrap();
        let v2_chain: espresso_api::proto::CatchupLeafChainResponse = client
            .get(&format!("v2/catchup/leaf-chain?height={catchup_height}"))
            .send()
            .await
            .unwrap();
        assert!(!v1_chain.is_empty());
        assert_eq!(
            v2_chain.leaves,
            v1_chain.iter().map(Into::into).collect::<Vec<_>>()
        );

        let v1 = client
            .get::<espresso_types::Certificate2<SeqTypes>>(&format!(
                "catchup/{catchup_height}/cert2"
            ))
            .send()
            .await;
        let v2 = client
            .get::<espresso_api::proto::Cert2Response>(&format!(
                "v2/catchup/cert2?height={catchup_height}"
            ))
            .send()
            .await;
        if let Some((v1, v2)) = both_or_same_status("cert2", v1, v2) {
            assert_eq!(v2.certificate, Some((&v1).into()));
        }

        let v1 = client
            .get::<hotshot_types::simple_certificate::LightClientStateUpdateCertificateV2<SeqTypes>>(
                "catchup/1/state-cert",
            )
            .send()
            .await;
        let v2 = client
            .get::<espresso_api::proto::StateCertV2Response>("v2/catchup/state-cert?epoch=1")
            .send()
            .await;
        if let Some((v1, v2)) = both_or_same_status("state-cert", v1, v2) {
            assert_eq!(v2, (&espresso_types::v0_4::StateCertQueryDataV2(v1)).into());
        }

        let known = leaf.block_header().chain_config().commit();
        let v1_config: espresso_types::v0_3::ChainConfig = client
            .get(&format!("catchup/chain-config/{known}"))
            .send()
            .await
            .unwrap();
        let v2_config: espresso_api::proto::CatchupChainConfigResponse = client
            .get(&format!("v2/catchup/chain-config?commitment={known}"))
            .send()
            .await
            .unwrap();
        assert_eq!(v2_config.chain_config, Some((&v1_config).into()));
        // A well-formed commitment of a config the node never saw, so both versions reach the
        // lookup rather than refusing to parse it.
        let unknown = espresso_types::v0_3::ChainConfig {
            chain_id: 999u64.into(),
            ..Default::default()
        }
        .commit();
        let v1_status = client
            .get::<serde_json::Value>(&format!("catchup/chain-config/{unknown}"))
            .send()
            .await
            .unwrap_err()
            .status;
        let v2_status = client
            .get::<serde_json::Value>(&format!("v2/catchup/chain-config?commitment={unknown}"))
            .send()
            .await
            .unwrap_err()
            .status;
        assert_ne!(v1_status, StatusCode::BAD_REQUEST);
        assert_eq!(v2_status, v1_status);

        for query in [
            format!("v2/catchup/fee-account?view=1&address=0x{account}").as_str(),
            "v2/catchup/blocks-frontier?height=1",
            "v2/catchup/leaf-chain",
            "v2/catchup/cert2",
            "v2/catchup/chain-config",
            "v2/catchup/reward-account?height=1&view=1",
            format!("v2/catchup/reward-account-v2?view=1&address=0x{account}").as_str(),
            "v2/catchup/reward-merkle-tree-v2?height=1",
            "v2/catchup/state-cert",
        ] {
            let err = client
                .get::<serde_json::Value>(query)
                .send()
                .await
                .unwrap_err();
            assert_eq!(err.status, StatusCode::BAD_REQUEST, "{query}");
        }
        for (route, body) in [
            (
                "v2/catchup/fee-accounts",
                serde_json::json!({ "height": 1, "addresses": [] }),
            ),
            (
                "v2/catchup/fee-accounts",
                serde_json::json!({ "height": 1, "view": 1, "addresses": ["0xnot-hex"] }),
            ),
            (
                "v2/catchup/reward-accounts",
                serde_json::json!({ "view": 1, "addresses": [] }),
            ),
            (
                "v2/catchup/reward-accounts",
                serde_json::json!({ "height": 1, "view": 1, "addresses": ["0xnot-hex"] }),
            ),
        ] {
            let err = client
                .post::<serde_json::Value>(route)
                .body_json(&body)
                .unwrap()
                .send()
                .await
                .unwrap_err();
            assert_eq!(err.status, StatusCode::BAD_REQUEST, "{route} {body}");
        }

        assert_v2_light_client_agrees_with_v1(
            &client,
            last_block,
            u64::from(namespace_counts[1].0),
        )
        .await;

        let v1_config = client
            .get::<espresso_types::config::PublicNetworkConfig>("config/hotshot")
            .send()
            .await
            .unwrap();
        let v1_hotshot = v1_config.hotshot_config().into_hotshot_config();
        let v2_hotshot: espresso_api::proto::HotshotConfigResponse =
            client.get("v2/config/hotshot").send().await.unwrap();
        // The handler destructures HotShotConfig exhaustively, so a field it forgets to serve is
        // a compile error. What that cannot catch is a field wired to the wrong source or scaled
        // wrongly, so every field is compared here, especially the millisecond conversions.
        assert_eq!(
            v2_hotshot,
            espresso_api::proto::HotshotConfigResponse {
                start_threshold_numerator: v1_hotshot.start_threshold.0,
                start_threshold_denominator: v1_hotshot.start_threshold.1,
                num_nodes_with_stake: v1_hotshot.num_nodes_with_stake.get() as u64,
                da_staked_committee_size: v1_hotshot.da_staked_committee_size as u64,
                next_view_timeout_ms: v1_hotshot.next_view_timeout,
                view_sync_timeout_ms: v1_hotshot.view_sync_timeout.as_millis() as u64,
                builder_timeout_ms: v1_hotshot.builder_timeout.as_millis() as u64,
                data_request_delay_ms: v1_hotshot.data_request_delay.as_millis() as u64,
                builder_urls: v1_hotshot
                    .builder_urls
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
                start_proposing_view: v1_hotshot.start_proposing_view,
                stop_proposing_view: v1_hotshot.stop_proposing_view,
                start_voting_view: v1_hotshot.start_voting_view,
                stop_voting_view: v1_hotshot.stop_voting_view,
                start_proposing_time: v1_hotshot.start_proposing_time,
                stop_proposing_time: v1_hotshot.stop_proposing_time,
                start_voting_time: v1_hotshot.start_voting_time,
                stop_voting_time: v1_hotshot.stop_voting_time,
                epoch_height: v1_hotshot.epoch_height,
                epoch_start_block: v1_hotshot.epoch_start_block,
                stake_table_capacity: v1_hotshot.stake_table_capacity as u64,
                drb_difficulty: v1_hotshot.drb_difficulty,
                drb_upgrade_difficulty: v1_hotshot.drb_upgrade_difficulty,
                known_nodes_with_stake: v1_hotshot
                    .known_nodes_with_stake
                    .iter()
                    .cloned()
                    .map(Into::into)
                    .collect(),
                known_da_nodes: v1_hotshot
                    .known_da_nodes
                    .iter()
                    .cloned()
                    .map(Into::into)
                    .collect(),
                da_committees: v1_hotshot
                    .da_committees
                    .iter()
                    .map(|da_committee| espresso_api::proto::VersionedDaCommittee {
                        start_version: da_committee.start_version.to_string(),
                        start_epoch: da_committee.start_epoch,
                        committee: da_committee
                            .committee
                            .iter()
                            .cloned()
                            .map(Into::into)
                            .collect(),
                    })
                    .collect(),
                fixed_leader_for_gpuvid: v1_hotshot.fixed_leader_for_gpuvid as u64,
                num_bootstrap: v1_hotshot.num_bootstrap as u64,
                commit_sha: v1_config.commit_sha().to_string(),
                indexed_da: v1_config.indexed_da(),
                builder: match v1_config.builder() {
                    hotshot_types::network::BuilderType::External => {
                        espresso_api::proto::BuilderType::External
                    },
                    hotshot_types::network::BuilderType::Simple => {
                        espresso_api::proto::BuilderType::Simple
                    },
                    hotshot_types::network::BuilderType::Random => {
                        espresso_api::proto::BuilderType::Random
                    },
                }
                .into(),
                ..Default::default()
            }
        );
        // The comparison above builds its expected value with the same `From<PeerConfig>` the
        // handler uses, so it would agree with itself. Check one peer against the v1 types.
        assert!(!v2_hotshot.known_nodes_with_stake.is_empty());
        assert!(!v2_hotshot.known_da_nodes.is_empty());
        let v1_peer = &v1_hotshot.known_nodes_with_stake[0];
        let v2_peer = &v2_hotshot.known_nodes_with_stake[0];
        let v2_entry = v2_peer.stake_table_entry.as_ref().unwrap();
        assert_eq!(
            v2_entry.consensus_key.as_ref().unwrap().key,
            v1_peer.stake_table_entry.stake_key.to_string()
        );
        assert_eq!(
            v2_entry.stake_amount,
            format!("{:#x}", v1_peer.stake_table_entry.stake_amount)
        );
        assert_eq!(
            v2_peer.state_ver_key.as_ref().unwrap().key,
            v1_peer.state_ver_key.to_string()
        );
        assert_eq!(
            v2_peer.connect_info.as_ref().unwrap().p2p_addr,
            v1_peer
                .connect_info
                .as_ref()
                .unwrap()
                .p2p_addr
                .unbracketed_string()
        );

        let v1_env: Vec<String> = client.get("config/env").send().await.unwrap();
        let v2_env: espresso_api::proto::EnvResponse =
            client.get("v2/config/env").send().await.unwrap();
        assert_eq!(
            v2_env
                .variables
                .iter()
                .map(|var| format!("{}={}", var.name, var.value))
                .collect::<Vec<_>>(),
            v1_env
        );

        // A TestNetwork registers no runtime config, which v1 reports as 404; v2 must not turn
        // that into a 500.
        let err = client
            .get::<serde_json::Value>("v2/config/runtime")
            .send()
            .await
            .unwrap_err();
        assert_eq!(err.status, StatusCode::NOT_FOUND);

        let v1_tables: Vec<TableSize> = client.get("database/table-sizes").send().await.unwrap();
        let v2_tables: espresso_api::proto::TableSizesResponse =
            client.get("v2/database/table-sizes").send().await.unwrap();
        // Names are stable; row counts and byte sizes are not, since the network keeps deciding
        // blocks between the two requests and Postgres reports both approximately.
        let sorted = |mut names: Vec<String>| {
            names.sort();
            names
        };
        assert_eq!(
            sorted(
                v2_tables
                    .tables
                    .iter()
                    .map(|t| t.table_name.clone())
                    .collect()
            ),
            sorted(v1_tables.iter().map(|t| t.table_name.clone()).collect())
        );
        // Postgres reports names schema-qualified (`hotshot.header`), SQLite bare.
        assert!(
            v2_tables
                .tables
                .iter()
                .any(|table| table.table_name.ends_with("header")),
            "{v2_tables:?}"
        );
        // Values drift like the counts above, so compare only whether each table reports a size.
        // That presence is the one thing the mapping could quietly change.
        let v1_sizes: HashMap<&str, bool> = v1_tables
            .iter()
            .map(|table| (table.table_name.as_str(), table.total_size_bytes.is_some()))
            .collect();
        for table in &v2_tables.tables {
            assert_eq!(
                v1_sizes.get(table.table_name.as_str()),
                Some(&table.total_size_bytes.is_some()),
                "{table:?}"
            );
        }

        // Nothing in the repository runs a deferred migration yet, so without these rows both
        // versions report an empty list and agree vacuously.
        {
            let db = D::connect(&D::tmp_options(&storage[0]), StorageConnectionType::Query)
                .await
                .unwrap();
            for (name, started_at, completed_at, last_offset) in [
                (
                    "backfill_done",
                    "2026-01-02T03:04:05.123456Z",
                    Some("2026-01-02T03:14:15Z"),
                    Some(4242i64),
                ),
                ("backfill_running", "2026-01-02T03:24:25.5Z", None, Some(0)),
            ] {
                let parse = |time: &str| {
                    chrono::DateTime::parse_from_rfc3339(time)
                        .unwrap()
                        .with_timezone(&chrono::Utc)
                };
                let migration = DeferredMigration {
                    name,
                    started_at: parse(started_at),
                    completed_at: completed_at.map(parse),
                    last_offset,
                };
                D::insert_deferred_migration(&db, migration).await.unwrap();
            }
        }

        // As raw JSON, so the timestamp strings are compared as v1 actually serves them.
        let v1_migrations: serde_json::Value = client
            .get("database/migration-status")
            .send()
            .await
            .unwrap();
        let v2_migrations: espresso_api::proto::MigrationStatusResponse = client
            .get("v2/database/migration-status")
            .send()
            .await
            .unwrap();
        let v1_migrations = v1_migrations.as_array().unwrap();
        assert_eq!(v1_migrations.len(), 2, "{v1_migrations:?}");
        assert_eq!(v2_migrations.migrations.len(), v1_migrations.len());
        for (v1, v2) in v1_migrations.iter().zip(&v2_migrations.migrations) {
            assert_eq!(v2.name, v1["name"].as_str().unwrap());
            assert_eq!(v2.started_at, v1["started_at"].as_str().unwrap());
            assert_eq!(
                v2.completed_at.as_deref(),
                v1["completed_at"].as_str(),
                "{v1:?}"
            );
            assert_eq!(v2.last_offset, v1["last_offset"].as_i64());
        }

        check_availability_v2_parity(&client, port, first_block, last_block).await;
        check_merklized_state_v2_parity(&client, last_block).await;
    }

    /// Every merklized-state response on v2 must be the conversion of what v1 serves for the same
    /// snapshot. The state is persisted behind decide, so this first waits for it to cover
    /// `last_block`, after which every snapshot below the state height is stable.
    async fn check_merklized_state_v2_parity(client: &HttpClient, last_block: u64) {
        use espresso_api::proto;

        let state_height = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let height: u64 = fetch(client, "block-state/block-height").await;
                if height > last_block {
                    return height;
                }
                sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .expect("merklized state never caught up");
        let v2: proto::StateHeightResponse = fetch(client, "v2/merklized-state/height").await;
        assert_eq!(v2.height, state_height);

        // A snapshot at `state_height` commits to the headers below it, so the newest one is a
        // member and gets a leaf-first path.
        let key = state_height - 1;
        let v1_block: MerkleProof<Commitment<Header>, u64, Sha3Node, 3> =
            fetch(client, &format!("block-state/{state_height}/{key}")).await;
        let expected = proto::MerklePathResponse::from(&v1_block);
        let v2: proto::MerklePathResponse = fetch(
            client,
            &format!("v2/merklized-state/block/path?key={key}&height={state_height}"),
        )
        .await;
        assert_eq!(v2, expected);
        let root: Header = fetch(client, &format!("availability/header/{state_height}")).await;
        let commit = root.block_merkle_tree_root();
        let v1_block: MerkleProof<Commitment<Header>, u64, Sha3Node, 3> =
            fetch(client, &format!("block-state/commit/{commit}/{key}")).await;
        let v2: proto::MerklePathResponse = fetch(
            client,
            &format!("v2/merklized-state/block/path?key={key}&commit={commit}"),
        )
        .await;
        assert_eq!(v2, proto::MerklePathResponse::from(&v1_block));

        // 0.6 charges no fees, but every test node prefunds the builder account at genesis, so it
        // is in the fee tree.
        let account = TestConfig::<5>::builder_key().fee_account();
        let v1_fee: MerkleProof<FeeAmount, FeeAccount, Sha3Node, 256> =
            fetch(client, &format!("fee-state/{state_height}/{account}")).await;
        let v2: proto::MerklePathResponse = fetch(
            client,
            &format!("v2/merklized-state/fee/path?address={account}&height={state_height}"),
        )
        .await;
        assert_eq!(v2, proto::MerklePathResponse::from(&v1_fee));

        let v1_balance: Option<FeeAmount> =
            fetch(client, &format!("fee-state/fee-balance/latest/{account}")).await;
        let v2: proto::FeeBalanceResponse = fetch(
            client,
            &format!("v2/merklized-state/fee/balance?address={account}"),
        )
        .await;
        assert_eq!(
            v2.balance,
            v1_balance.expect("the builder has a balance").0.to_string()
        );
        // An account the tree has never seen is a zero balance, not an error.
        let unknown = FeeAccount::from(alloy::primitives::Address::repeat_byte(0xee));
        let v1_balance: Option<FeeAmount> =
            fetch(client, &format!("fee-state/fee-balance/latest/{unknown}")).await;
        assert!(v1_balance.is_none());
        let v2: proto::FeeBalanceResponse = fetch(
            client,
            &format!("v2/merklized-state/fee/balance?address={unknown}"),
        )
        .await;
        assert_eq!(v2.balance, "0");

        let beyond = state_height + 1_000;
        for (v1, v2) in [
            (
                format!("block-state/{beyond}/{key}"),
                format!("v2/merklized-state/block/path?key={key}&height={beyond}"),
            ),
            (
                format!("block-state/commit/not-a-commitment/{key}"),
                format!("v2/merklized-state/block/path?key={key}&commit=not-a-commitment"),
            ),
            (
                format!("fee-state/{state_height}/not-an-address"),
                format!("v2/merklized-state/fee/path?address=not-an-address&height={state_height}"),
            ),
        ] {
            assert_eq!(
                error_status(client, &v2).await,
                error_status(client, &v1).await,
                "{v2}"
            );
        }
        for missing_selector in [
            format!("block/path?key={key}"),
            format!("block/path?key={key}&height={state_height}&commit={commit}"),
            format!("block/path?height={state_height}"),
            "fee/balance".to_owned(),
        ] {
            let status =
                error_status(client, &format!("v2/merklized-state/{missing_selector}")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{missing_selector}");
        }
    }

    /// Every availability response on v2 must be the conversion of what v1 serves for the same
    /// request, with v2's query parameters selecting what v1's path segments do.
    async fn check_availability_v2_parity(
        client: &HttpClient,
        port: u16,
        first_block: u64,
        last_block: u64,
    ) {
        use espresso_api::proto;
        use espresso_types::{Header, NamespaceProofQueryData};
        use hotshot_query_service::availability::{
            BlockQueryData, BlockSummaryQueryData, LeafQueryData, Limits, PayloadQueryData,
            TransactionQueryData, TransactionWithProofQueryData, VidCommonQueryData,
        };

        let v1_limits: Limits = fetch(client, "availability/limits").await;
        let limits: proto::LimitsResponse = fetch(client, "v2/availability/limits").await;
        assert_eq!(
            limits.small_object_range_limit,
            v1_limits.small_object_range_limit as u64
        );
        assert_eq!(
            limits.large_object_range_limit,
            v1_limits.large_object_range_limit as u64
        );
        assert!(limits.namespace_proof_range_limit > 0);

        // A payload hash can match several blocks, so v1's answer for it is the reference rather
        // than block 1.
        let v1_header: Header = fetch(client, "availability/header/1").await;
        let header = proto::HeaderResponse::from(&v1_header);
        let payload_hash = v1_header.payload_commitment();
        let by_payload_hash: Header = fetch(
            client,
            &format!("availability/header/payload-hash/{payload_hash}"),
        )
        .await;
        for (query, expected) in [
            ("height=1".to_string(), header.clone()),
            (format!("hash={}", v1_header.commit()), header.clone()),
            (
                format!("payloadHash={payload_hash}"),
                proto::HeaderResponse::from(&by_payload_hash),
            ),
        ] {
            let v2: proto::HeaderResponse =
                fetch(client, &format!("v2/availability/header?{query}")).await;
            assert_eq!(v2, expected, "{query}");
        }

        let v1_leaf: LeafQueryData<SeqTypes> = fetch(client, "availability/leaf/1").await;
        let leaf = proto::LeafResponse::from(&v1_leaf);
        for query in ["height=1".to_string(), format!("hash={}", v1_leaf.hash())] {
            let v2: proto::LeafResponse =
                fetch(client, &format!("v2/availability/leaf?{query}")).await;
            assert_eq!(v2, leaf, "{query}");
        }

        let v1_block: BlockQueryData<SeqTypes> = fetch(client, "availability/block/1").await;
        let block = proto::BlockResponse::from(&v1_block);
        let block_hash = v1_block.hash();
        let by_payload_hash: BlockQueryData<SeqTypes> = fetch(
            client,
            &format!("availability/block/payload-hash/{payload_hash}"),
        )
        .await;
        for (query, expected) in [
            ("height=1".to_string(), block.clone()),
            (format!("hash={block_hash}"), block.clone()),
            (
                format!("payloadHash={payload_hash}"),
                proto::BlockResponse::from(&by_payload_hash),
            ),
        ] {
            let v2: proto::BlockResponse =
                fetch(client, &format!("v2/availability/block?{query}")).await;
            assert_eq!(v2, expected, "{query}");
        }

        let v1_payload: PayloadQueryData<SeqTypes> = fetch(client, "availability/payload/1").await;
        let payload = proto::PayloadResponse::from(&v1_payload);
        let by_hash: PayloadQueryData<SeqTypes> =
            fetch(client, &format!("availability/payload/hash/{payload_hash}")).await;
        for (query, expected) in [
            ("height=1".to_string(), payload.clone()),
            (format!("blockHash={block_hash}"), payload.clone()),
            (
                format!("hash={payload_hash}"),
                proto::PayloadResponse::from(&by_hash),
            ),
        ] {
            let v2: proto::PayloadResponse =
                fetch(client, &format!("v2/availability/payload?{query}")).await;
            assert_eq!(v2, expected, "{query}");
        }

        let v1_vid: VidCommonQueryData<SeqTypes> = fetch(client, "availability/vid/common/1").await;
        let vid = proto::VidCommonResponse::try_from(&v1_vid).unwrap();
        let by_payload_hash: VidCommonQueryData<SeqTypes> = fetch(
            client,
            &format!("availability/vid/common/payload-hash/{payload_hash}"),
        )
        .await;
        for (query, expected) in [
            ("height=1".to_string(), vid.clone()),
            (format!("hash={block_hash}"), vid.clone()),
            (
                format!("payloadHash={payload_hash}"),
                proto::VidCommonResponse::try_from(&by_payload_hash).unwrap(),
            ),
        ] {
            let v2: proto::VidCommonResponse =
                fetch(client, &format!("v2/availability/vid-common?{query}")).await;
            assert_eq!(v2, expected, "{query}");
        }

        // Transactions are submitted only after connecting, so block 1 is empty and `last_block` is
        // the one height known to carry a transaction.
        for height in [1, last_block] {
            let v1: BlockSummaryQueryData<SeqTypes> =
                fetch(client, &format!("availability/block/summary/{height}")).await;
            let v2: proto::BlockSummaryResponse = fetch(
                client,
                &format!("v2/availability/block-summary?height={height}"),
            )
            .await;
            assert_eq!(v2, proto::BlockSummaryResponse::from(&v1), "{height}");
        }

        let v1_tx: TransactionQueryData<SeqTypes> = fetch(
            client,
            &format!("availability/transaction/{last_block}/0/noproof"),
        )
        .await;
        let tx = proto::TransactionResponse::from(&v1_tx);
        let v1_proven: TransactionWithProofQueryData<SeqTypes> = fetch(
            client,
            &format!("availability/transaction/{last_block}/0/proof"),
        )
        .await;
        let proven = proto::TransactionWithProofResponse::try_from(&v1_proven).unwrap();
        for query in [
            format!("height={last_block}&index=0"),
            format!("hash={}", v1_tx.hash()),
        ] {
            let v2: proto::TransactionResponse =
                fetch(client, &format!("v2/availability/transaction?{query}")).await;
            assert_eq!(v2, tx, "{query}");
            let v2: proto::TransactionWithProofResponse = fetch(
                client,
                &format!("v2/availability/transaction-proof?{query}"),
            )
            .await;
            assert_eq!(v2, proven, "{query}");
        }
        // A 0.6 block is disseminated with AvidmGf2, so the proof must land on that arm and carry
        // the namespace proof of a non-empty transaction.
        let Some(proto::tx_proof::Proof::V2(v2)) = proven.proof.unwrap().proof else {
            panic!("a 0.6 block's inclusion proof is AvidmGf2");
        };
        assert!(v2.ns_proof.is_some());

        // 102 is the namespace of the last submitted transaction, so `last_block` carries it.
        let v1_proof: NamespaceProofQueryData = fetch(
            client,
            &format!("availability/block/{last_block}/namespace/102"),
        )
        .await;
        assert!(v1_proof.proof.is_some() && !v1_proof.transactions.is_empty());
        let proof = proto::NamespaceProofResponse::try_from(&v1_proof).unwrap();
        let last: BlockQueryData<SeqTypes> =
            fetch(client, &format!("availability/block/{last_block}")).await;
        for selector in [
            format!("height={last_block}"),
            format!("hash={}", last.hash()),
            format!("payloadHash={}", last.payload_hash()),
        ] {
            let v2: proto::NamespaceProofResponse = fetch(
                client,
                &format!("v2/availability/namespace-proof?{selector}&namespace=102"),
            )
            .await;
            assert_eq!(v2, proof, "{selector}");
        }
        // A namespace no block carries is an absent proof, not an error.
        let v1_absent: NamespaceProofQueryData =
            fetch(client, "availability/block/1/namespace/4294967295").await;
        assert!(v1_absent.proof.is_none() && v1_absent.transactions.is_empty());
        let v2_absent: proto::NamespaceProofResponse = fetch(
            client,
            "v2/availability/namespace-proof?height=1&namespace=4294967295",
        )
        .await;
        assert_eq!(
            v2_absent,
            proto::NamespaceProofResponse::try_from(&v1_absent).unwrap()
        );

        for missing_selector in [
            "header",
            "header?height=1&hash=x",
            "leaf",
            "block",
            "vid-common",
            "transaction?height=1",
            "namespace-proof?namespace=1",
            "block-range?from=0",
            // Without `from`, a stream would replay the chain from genesis.
            "stream/headers",
        ] {
            let status = error_status(client, &format!("v2/availability/{missing_selector}")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{missing_selector}");
        }

        for route in [
            "availability/state-cert/1000000",
            "v2/availability/state-cert?epoch=1000000",
            "availability/state-cert-v2/1000000",
            "v2/availability/state-cert-v2?epoch=1000000",
        ] {
            assert_eq!(
                error_status(client, route).await,
                StatusCode::NOT_FOUND,
                "{route}"
            );
        }

        // No cert2 exists for a height the network never reaches, and a block this network built
        // has no bad encoding to prove. These only show both versions refusing alike. The
        // conversions are covered by the reference-vector tests.
        for (v1, v2) in [
            (
                format!("availability/incorrect-encoding-proof/{last_block}/102"),
                format!(
                    "v2/availability/incorrect-encoding-proof?height={last_block}&namespace=102"
                ),
            ),
            (
                "availability/cert2/1000000".to_string(),
                "v2/availability/cert2?height=1000000".to_string(),
            ),
        ] {
            assert_eq!(
                error_status(client, &v2).await,
                error_status(client, &v1).await,
                "{v2}"
            );
        }

        check_ranges_v2_parity(client, &limits, first_block, last_block).await;

        // Each stream's first frame is the unary answer for the height it starts from.
        assert_eq!(
            first_sse_frame::<proto::LeafResponse>(port, "leaves?from=1").await,
            leaf
        );
        assert_eq!(
            first_sse_frame::<proto::HeaderResponse>(port, "headers?from=1").await,
            header
        );
        assert_eq!(
            first_sse_frame::<proto::BlockResponse>(port, "blocks?from=1").await,
            block
        );
        assert_eq!(
            first_sse_frame::<proto::PayloadResponse>(port, "payloads?from=1").await,
            payload
        );
        assert_eq!(
            first_sse_frame::<proto::VidCommonResponse>(port, "vid-common?from=1").await,
            vid
        );
        let streamed: proto::TransactionResponse =
            first_sse_frame(port, &format!("transactions?from={last_block}")).await;
        assert_eq!(streamed, tx);
        let streamed: proto::NamespaceProofResponse = first_sse_frame(
            port,
            &format!("namespace-proofs?from={last_block}&namespace=102"),
        )
        .await;
        assert_eq!(streamed, proof);
        // From `first_block`, whose transaction is in namespace 101, the filter must skip ahead.
        let streamed: proto::TransactionResponse = first_sse_frame(
            port,
            &format!("transactions?from={first_block}&namespace=102"),
        )
        .await;
        let v1: TransactionQueryData<SeqTypes> = fetch(
            client,
            &format!("availability/transaction/hash/{}/noproof", streamed.hash),
        )
        .await;
        assert_eq!(v1.namespace().0, 102);
        assert_eq!(streamed, proto::TransactionResponse::from(&v1));
    }

    /// The range and batch endpoints reuse the single lookups' item conversions, so what these
    /// pin is that the bounds select what v1's do, and that each is held to its own limit class.
    async fn check_ranges_v2_parity(
        client: &HttpClient,
        limits: &espresso_api::proto::LimitsResponse,
        first_block: u64,
        last_block: u64,
    ) {
        use espresso_api::proto;
        use hotshot_query_service::availability::{
            BlockQueryData, BlockSummaryQueryData, LeafQueryData, PayloadQueryData,
            VidCommonQueryData,
        };

        let (from, until) = (first_block, last_block + 1);
        let bounds = format!("{from}/{until}");
        let query = format!("from={from}&until={until}");

        let headers: Vec<espresso_types::Header> =
            fetch(client, &format!("availability/header/{bounds}")).await;
        let v2_headers: proto::HeaderRangeResponse =
            fetch(client, &format!("v2/availability/header-range?{query}")).await;
        assert_eq!(v2_headers, proto::HeaderRangeResponse::from(&*headers));
        let leaves: Vec<LeafQueryData<SeqTypes>> =
            fetch(client, &format!("availability/leaf/{bounds}")).await;
        let v2_leaves: proto::LeafRangeResponse =
            fetch(client, &format!("v2/availability/leaf-range?{query}")).await;
        assert_eq!(v2_leaves, proto::LeafRangeResponse::from(&*leaves));
        let blocks: Vec<BlockQueryData<SeqTypes>> =
            fetch(client, &format!("availability/block/{bounds}")).await;
        let v2_blocks: proto::BlockRangeResponse =
            fetch(client, &format!("v2/availability/block-range?{query}")).await;
        assert_eq!(v2_blocks, proto::BlockRangeResponse::from(&*blocks));
        let payloads: Vec<PayloadQueryData<SeqTypes>> =
            fetch(client, &format!("availability/payload/{bounds}")).await;
        let v2_payloads: proto::PayloadRangeResponse =
            fetch(client, &format!("v2/availability/payload-range?{query}")).await;
        assert_eq!(v2_payloads, proto::PayloadRangeResponse::from(&*payloads));
        let vid: Vec<VidCommonQueryData<SeqTypes>> =
            fetch(client, &format!("availability/vid/common/{bounds}")).await;
        let v2_vid: proto::VidCommonRangeResponse =
            fetch(client, &format!("v2/availability/vid-common-range?{query}")).await;
        assert_eq!(
            v2_vid,
            proto::VidCommonRangeResponse::try_from(&*vid).unwrap()
        );
        let summaries: Vec<BlockSummaryQueryData<SeqTypes>> =
            fetch(client, &format!("availability/block/summaries/{bounds}")).await;
        let v2_summaries: proto::BlockSummaryRangeResponse = fetch(
            client,
            &format!("v2/availability/block-summary-range?{query}"),
        )
        .await;
        assert_eq!(
            v2_summaries,
            proto::BlockSummaryRangeResponse::from(&*summaries)
        );
        let proofs: Vec<espresso_types::NamespaceProofQueryData> = fetch(
            client,
            &format!("availability/block/{bounds}/namespace/102"),
        )
        .await;
        let v2_proofs: proto::NamespaceProofRangeResponse = fetch(
            client,
            &format!("v2/availability/namespace-proof-range?{query}&namespace=102"),
        )
        .await;
        assert_eq!(
            v2_proofs,
            proto::NamespaceProofRangeResponse::try_from(&*proofs).unwrap()
        );

        // One height past each class's limit, so an endpoint held to the wrong class would pass
        // where v1 refuses.
        let small = limits.small_object_range_limit + 1;
        let large = limits.large_object_range_limit + 1;
        let namespace = limits.namespace_proof_range_limit + 1;
        for (v1, v2) in [
            (
                format!("availability/leaf/0/{small}"),
                format!("v2/availability/leaf-range?from=0&until={small}"),
            ),
            (
                format!("availability/vid/common/0/{small}"),
                format!("v2/availability/vid-common-range?from=0&until={small}"),
            ),
            (
                format!("availability/header/0/{large}"),
                format!("v2/availability/header-range?from=0&until={large}"),
            ),
            (
                format!("availability/block/0/{large}"),
                format!("v2/availability/block-range?from=0&until={large}"),
            ),
            (
                format!("availability/payload/0/{large}"),
                format!("v2/availability/payload-range?from=0&until={large}"),
            ),
            (
                format!("availability/block/summaries/0/{large}"),
                format!("v2/availability/block-summary-range?from=0&until={large}"),
            ),
            (
                format!("availability/block/0/{namespace}/namespace/102"),
                format!(
                    "v2/availability/namespace-proof-range?from=0&until={namespace}&namespace=102"
                ),
            ),
        ] {
            let v1_status = error_status(client, &v1).await;
            let v2_status = error_status(client, &v2).await;
            assert_eq!(v2_status, StatusCode::BAD_REQUEST, "{v2}");
            assert_eq!(v2_status, v1_status, "{v2}");
        }

        // Two ranges with a gap between them, which is the case the batch endpoints exist for.
        let ranges = [first_block..first_block + 1, last_block..last_block + 1];
        let body = serde_json::json!({
            "ranges": ranges
                .iter()
                .map(|range| serde_json::json!({"from": range.start, "until": range.end}))
                .collect::<Vec<_>>(),
        });
        let leaves: Vec<LeafQueryData<SeqTypes>> =
            post(client, "availability/leaf/ranges", &ranges).await;
        assert_eq!(leaves.len(), 2);
        let v2_leaves: proto::LeafRangeResponse =
            post(client, "v2/availability/leaf-ranges", &body).await;
        assert_eq!(v2_leaves, proto::LeafRangeResponse::from(&*leaves));
        let blocks: Vec<BlockQueryData<SeqTypes>> =
            post(client, "availability/block/ranges", &ranges).await;
        let v2_blocks: proto::BlockRangeResponse =
            post(client, "v2/availability/block-ranges", &body).await;
        assert_eq!(v2_blocks, proto::BlockRangeResponse::from(&*blocks));
        let vid: Vec<VidCommonQueryData<SeqTypes>> =
            post(client, "availability/vid/common/ranges", &ranges).await;
        let v2_vid: proto::VidCommonRangeResponse =
            post(client, "v2/availability/vid-common-ranges", &body).await;
        assert_eq!(
            v2_vid,
            proto::VidCommonRangeResponse::try_from(&*vid).unwrap()
        );
        // Out of order is refused by the shared validation, and an absent bound by v2's own.
        for body in [
            serde_json::json!({"ranges": [
                {"from": last_block, "until": last_block + 1},
                {"from": first_block, "until": first_block + 1},
            ]}),
            serde_json::json!({"ranges": [{"from": first_block}]}),
        ] {
            let err = client
                .post::<proto::BlockRangeResponse>("v2/availability/block-ranges")
                .body_json(&body)
                .unwrap()
                .send()
                .await
                .unwrap_err();
            assert_eq!(err.status, StatusCode::BAD_REQUEST, "{body}");
        }
    }

    /// Every reward-state response on v2 must be the conversion of what v1 serves for the same
    /// request. `height` must be one the light client contract finalized, since only those carry
    /// stored proofs, and `address` an account in the reward tree.
    async fn check_reward_state_v2_parity(
        client: &HttpClient,
        height: u64,
        address: alloy::primitives::Address,
    ) {
        use espresso_api::proto;

        let v1_balance: espresso_types::v0_3::RewardAmount = fetch(
            client,
            &format!("reward-state-v2/reward-balance/{height}/{address}"),
        )
        .await;
        let v2: proto::RewardBalanceResponse = fetch(
            client,
            &format!("v2/merklized-state/reward/balance?address={address}&height={height}"),
        )
        .await;
        assert_eq!(v2.balance, v1_balance.to_string());
        let v1_latest: espresso_types::v0_3::RewardAmount = fetch(
            client,
            &format!("reward-state-v2/reward-balance/latest/{address}"),
        )
        .await;
        let v2: proto::RewardBalanceResponse = fetch(
            client,
            &format!("v2/merklized-state/reward/balance?address={address}"),
        )
        .await;
        assert_eq!(v2.balance, v1_latest.to_string());

        for (v1, v2) in [
            (
                format!("reward-state-v2/proof/{height}/{address}"),
                format!("v2/merklized-state/reward/proof?address={address}&height={height}"),
            ),
            (
                format!("reward-state-v2/proof/latest/{address}"),
                format!("v2/merklized-state/reward/proof?address={address}"),
            ),
        ] {
            let v1_proof: RewardAccountQueryDataV2 = fetch(client, &v1).await;
            assert!(matches!(
                v1_proof.proof.proof,
                RewardMerkleProofV2::Presence(_)
            ));
            let v2_proof: proto::RewardAccountProofResponse = fetch(client, &v2).await;
            assert_eq!(
                v2_proof,
                proto::RewardAccountProofResponse::from(v1_proof),
                "{v2}"
            );
        }

        let v1_claim: RewardClaimInput = fetch(
            client,
            &format!("reward-state-v2/reward-claim-input/{height}/{address}"),
        )
        .await;
        let v2: proto::RewardClaimInputResponse = fetch(
            client,
            &format!("v2/merklized-state/reward/claim-input?address={address}&height={height}"),
        )
        .await;
        assert_eq!(v2.lifetime_rewards, v1_claim.lifetime_rewards.to_string());
        assert_eq!(
            v2.auth_data,
            alloy::primitives::Bytes::from(v1_claim.auth_data).to_string()
        );

        // v1 reverses each page, and v2 serves the tree's own order.
        let v1_amounts: Vec<(
            alloy::primitives::Address,
            espresso_types::v0_3::RewardAmount,
        )> = fetch(
            client,
            &format!("reward-state-v2/reward-amounts/{height}/0/1000"),
        )
        .await;
        let v2: proto::RewardAmountsResponse = fetch(
            client,
            &format!("v2/merklized-state/reward/amounts?height={height}&offset=0&limit=1000"),
        )
        .await;
        assert!(!v1_amounts.is_empty());
        assert_eq!(
            v2.amounts,
            v1_amounts
                .iter()
                .rev()
                .map(|(address, amount)| proto::RewardAmountPair {
                    address: address.to_string(),
                    amount: amount.to_string(),
                })
                .collect::<Vec<_>>()
        );

        let v1_tree: Vec<u8> = fetch(
            client,
            &format!("reward-state-v2/reward-merkle-tree-v2/{height}"),
        )
        .await;
        let v2: proto::RewardMerkleTreeV2Response = fetch(
            client,
            &format!("v2/merklized-state/reward/tree?height={height}"),
        )
        .await;
        assert_eq!(v2.tree, v1_tree);

        let absent = alloy::primitives::Address::with_last_byte(0xaa);
        let beyond = height + 1_000_000;
        for (v1, v2) in [
            (
                format!("reward-state-v2/reward-balance/{height}/{absent}"),
                format!("v2/merklized-state/reward/balance?address={absent}&height={height}"),
            ),
            (
                format!("reward-state-v2/proof/{height}/{absent}"),
                format!("v2/merklized-state/reward/proof?address={absent}&height={height}"),
            ),
            (
                format!("reward-state-v2/reward-claim-input/{height}/{absent}"),
                format!("v2/merklized-state/reward/claim-input?address={absent}&height={height}"),
            ),
            (
                format!("reward-state-v2/reward-balance/{height}/not-an-address"),
                format!("v2/merklized-state/reward/balance?address=not-an-address&height={height}"),
            ),
            (
                format!("reward-state-v2/reward-balance/{beyond}/{address}"),
                format!("v2/merklized-state/reward/balance?address={address}&height={beyond}"),
            ),
            (
                format!("reward-state-v2/reward-amounts/{height}/0/10001"),
                format!("v2/merklized-state/reward/amounts?height={height}&offset=0&limit=10001"),
            ),
            (
                format!("reward-state-v2/reward-amounts/{height}/1000000/10"),
                format!(
                    "v2/merklized-state/reward/amounts?height={height}&offset=1000000&limit=10"
                ),
            ),
        ] {
            assert_eq!(
                error_status(client, &v2).await,
                error_status(client, &v1).await,
                "{v2}"
            );
        }
        for missing in [
            "balance".to_owned(),
            "proof".to_owned(),
            format!("claim-input?address={address}"),
            format!("claim-input?height={height}"),
            format!("amounts?height={height}&offset=0"),
            "tree".to_owned(),
        ] {
            let status =
                error_status(client, &format!("v2/merklized-state/reward/{missing}")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{missing}");
        }
    }

    type HttpClient = Client<ClientErr, StaticVersion<0, 1>>;

    async fn fetch<T>(client: &HttpClient, route: &str) -> T
    where
        T: serde::de::DeserializeOwned,
    {
        client
            .get(route)
            .send()
            .await
            .unwrap_or_else(|err| panic!("{route}: {err}"))
    }

    async fn post<T, B>(client: &HttpClient, route: &str, body: &B) -> T
    where
        T: serde::de::DeserializeOwned,
        B: serde::Serialize,
    {
        client
            .post(route)
            .body_json(body)
            .unwrap()
            .send()
            .await
            .unwrap_or_else(|err| panic!("{route}: {err}"))
    }

    async fn error_status(client: &HttpClient, route: &str) -> StatusCode {
        client
            .get::<serde_json::Value>(route)
            .send()
            .await
            .expect_err(route)
            .status
    }

    /// The first data frame of a v2 availability stream, read under a deadline since a stream
    /// never ends on its own.
    async fn first_sse_frame<T>(port: u16, stream: &str) -> T
    where
        T: serde::de::DeserializeOwned,
    {
        let mut response = reqwest::Client::new()
            .get(format!(
                "http://localhost:{port}/v2/availability/stream/{stream}"
            ))
            .header("Accept", "text/event-stream")
            .send()
            .await
            .unwrap();
        assert!(
            response.headers()["content-type"]
                .to_str()
                .unwrap()
                .starts_with("text/event-stream"),
            "{stream}: {:?}",
            response.headers()
        );
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
        let mut body = Vec::new();
        loop {
            let chunk = tokio::time::timeout_at(deadline, response.chunk())
                .await
                .unwrap_or_else(|_| panic!("{stream}: no event before the deadline"))
                .unwrap()
                .expect("stream still open");
            body.extend_from_slice(&chunk);
            // An event ends at a blank line and a chunk boundary can split one, even mid
            // character, so only the events before the last blank line are decoded. A keep-alive
            // comment is a complete event with no data line, which is skipped.
            let Some(end) = body.windows(2).rposition(|pair| pair == b"\n\n") else {
                continue;
            };
            let complete = std::str::from_utf8(&body[..end]).unwrap();
            if let Some(data) = complete
                .split("\n\n")
                .find_map(|event| event.lines().find_map(|line| line.strip_prefix("data:")))
            {
                return serde_json::from_str(data.trim())
                    .unwrap_or_else(|err| panic!("{stream}: {err}: {data}"));
            }
        }
    }

    /// Asks both versions for each light-client proof of the block at `height`, where `namespace`
    /// has transactions, and holds every v2 response to the v1 proof re-encoded.
    async fn assert_v2_light_client_agrees_with_v1(
        client: &Client<ClientErr, StaticVersion<0, 1>>,
        height: u64,
        namespace: u64,
    ) {
        use espresso_api::proto;

        let payloads_to_proto = |proofs: &[PayloadProof]| {
            proofs
                .iter()
                .map(|proof| proto::LightClientPayloadProofResponse::try_from(proof).unwrap())
                .collect::<Vec<_>>()
        };

        let v1_leaf: LeafProof = client
            .get(&format!("light-client/leaf/{height}"))
            .send()
            .await
            .unwrap();
        let v2_leaf: proto::LightClientLeafProofResponse = client
            .get(&format!("v2/light-client/leaf?height={height}"))
            .send()
            .await
            .unwrap();
        assert_eq!(v2_leaf, (&v1_leaf).into());

        let root = height + 1;
        let v1_assumed: LeafProof = client
            .get(&format!("light-client/leaf/{height}/{root}"))
            .send()
            .await
            .unwrap();
        let v2_assumed: proto::LightClientLeafProofResponse = client
            .get(&format!(
                "v2/light-client/leaf?height={height}&finalized={root}"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(v2_assumed, (&v1_assumed).into());

        let v1_header: HeaderProof = client
            .get(&format!("light-client/header/{root}/{height}"))
            .send()
            .await
            .unwrap();
        let v2_header: proto::LightClientHeaderProofResponse = client
            .get(&format!(
                "v2/light-client/header?root={root}&height={height}"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(
            v2_header,
            proto::LightClientHeaderProofResponse {
                header: Some(v1_header.header().into()),
                proof: Some(v1_header.proof().into()),
            }
        );

        let v1_payload: PayloadProof = client
            .get(&format!("light-client/payload/{height}"))
            .send()
            .await
            .unwrap();
        let v2_payload: proto::LightClientPayloadProofResponse = client
            .get(&format!("v2/light-client/payload?height={height}"))
            .send()
            .await
            .unwrap();
        assert_eq!(v2_payload, (&v1_payload).try_into().unwrap());

        let v1_payloads: Vec<PayloadProof> = client
            .get(&format!("light-client/payload/{height}/{root}"))
            .send()
            .await
            .unwrap();
        let v2_payloads: proto::LightClientPayloadProofRangeResponse = client
            .get(&format!(
                "v2/light-client/payload-range?from={height}&until={root}"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(v2_payloads.proofs, payloads_to_proto(&v1_payloads));

        let v1_batch: Vec<PayloadProof> = client
            .post("light-client/payload/ranges")
            .body_json(&std::iter::once(height..root).collect::<Vec<_>>())
            .unwrap()
            .send()
            .await
            .unwrap();
        let v2_batch: proto::LightClientPayloadProofRangeResponse = client
            .post("v2/light-client/payload-ranges")
            .body_json(&proto::GetLightClientPayloadProofRangesRequest {
                ranges: vec![proto::HeightRange {
                    from: Some(height),
                    until: Some(root),
                }],
            })
            .unwrap()
            .send()
            .await
            .unwrap();
        assert_eq!(v2_batch.proofs, payloads_to_proto(&v1_batch));

        let absent = 999;
        for ns in [namespace, absent] {
            let v1_ns: NamespaceProof = client
                .get(&format!("light-client/namespace/{height}/{ns}"))
                .send()
                .await
                .unwrap();
            let v2_ns: proto::LightClientNamespaceProofResponse = client
                .get(&format!(
                    "v2/light-client/namespace?height={height}&namespace={ns}"
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(v1_ns.contents().is_some(), ns == namespace, "{ns}");
            assert_eq!(v2_ns, (&v1_ns).try_into().unwrap(), "{ns}");
        }

        let v1_range: Vec<NamespaceProof> = client
            .get(&format!(
                "light-client/namespace/{height}/{root}/{namespace}"
            ))
            .send()
            .await
            .unwrap();
        let v2_range: proto::LightClientNamespaceProofRangeResponse = client
            .get(&format!(
                "v2/light-client/namespace-range?from={height}&until={root}&namespace={namespace}"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(
            v2_range.proofs,
            v1_range
                .iter()
                .map(|proof| proto::LightClientNamespaceProofResponse::try_from(proof).unwrap())
                .collect::<Vec<_>>()
        );

        let encoded = tagged_base64::TaggedBase64::new(
            ::light_client::client::NAMESPACES_PARAM_TAG,
            &serde_json::to_vec(&[namespace, absent]).unwrap(),
        )
        .unwrap();
        let v1_blocks: Vec<std::collections::HashMap<u64, NamespaceProof>> = client
            .get(&format!(
                "light-client/namespaces/{height}/{root}/{encoded}"
            ))
            .send()
            .await
            .unwrap();
        let v2_blocks: proto::LightClientNamespacesProofRangeResponse = client
            .post("v2/light-client/namespaces-range")
            .body_json(&proto::GetLightClientNamespacesProofRangeRequest {
                from: Some(height),
                until: Some(root),
                namespaces: Vec::from([namespace, absent]),
            })
            .unwrap()
            .send()
            .await
            .unwrap();
        assert_eq!(
            v2_blocks.blocks,
            v1_blocks
                .iter()
                .map(|block| proto::LightClientNamespacesProof {
                    proofs: block
                        .iter()
                        .filter_map(|(ns, proof)| {
                            Some((*ns, proof.contents()?.try_into().unwrap()))
                        })
                        .collect(),
                })
                .collect::<Vec<_>>(),
        );

        for query in [
            format!("light-client/namespace/{}/{namespace}", u64::MAX),
            format!(
                "v2/light-client/namespace?height={}&namespace={namespace}",
                u64::MAX
            ),
        ] {
            let err = client
                .get::<serde_json::Value>(&query)
                .send()
                .await
                .unwrap_err();
            assert_eq!(err.status, StatusCode::NOT_FOUND, "{query}");
        }

        for query in [
            "v2/light-client/leaf".to_owned(),
            format!("v2/light-client/leaf?height={height}&block_hash=BLOCK~AA"),
            format!("v2/light-client/header?height={height}"),
            format!("v2/light-client/header?root={root}"),
            "v2/light-client/stake-table".to_owned(),
            format!("v2/light-client/namespace?height={height}"),
            format!("v2/light-client/payload-range?from={height}"),
            format!("v2/light-client/payload-range?from={root}&until={height}"),
            format!("v2/light-client/namespace?height={height}&namespace=4294967296"),
        ] {
            let err = client
                .get::<serde_json::Value>(&query)
                .send()
                .await
                .unwrap_err();
            assert_eq!(err.status, StatusCode::BAD_REQUEST, "{query}");
        }

        for namespaces in [(0..=100).collect::<Vec<u64>>(), vec![1 << 32]] {
            let err = client
                .post::<serde_json::Value>("v2/light-client/namespaces-range")
                .body_json(
                    &espresso_api::proto::GetLightClientNamespacesProofRangeRequest {
                        from: Some(height),
                        until: Some(root),
                        namespaces,
                    },
                )
                .unwrap()
                .send()
                .await
                .unwrap_err();
            assert_eq!(err.status, StatusCode::BAD_REQUEST);
        }
    }

    use rand::thread_rng;

    #[apply(sql_data_sources)]
    async fn test_aggregator_namespace_endpoints<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        let mut rng = thread_rng();

        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");

        let url = format!("http://localhost:{port}").parse().unwrap();
        tracing::info!("Sequencer URL = {url}");
        let client: Client<ClientErr, StaticVersion<0, 1>> = Client::new(url);

        let options = Options::with_port(port).submit(Default::default());
        const NUM_NODES: usize = 2;
        // Initialize storage for each node
        let storage = join_all((0..NUM_NODES).map(|_| D::create_storage())).await;

        let persistence_options: [_; NUM_NODES] = storage
            .iter()
            .map(<D as TestableSequencerDataSource>::persistence_options)
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();

        let network_config = TestConfigBuilder::default().build();

        let config = TestNetworkConfigBuilder::<NUM_NODES, _, _>::with_num_nodes()
            .api_config(D::options(&storage[0], options))
            .network_config(network_config)
            .persistences(persistence_options.clone())
            .build();
        let network = TestNetwork::new(config, TEST_UPGRADE).await;
        let mut events = network.server.event_stream();
        let start = Instant::now();
        let mut total_transactions = 0;
        let mut tx_heights = Vec::new();
        let mut sizes = HashMap::new();
        // inserting transactions for some namespaces
        // the number of transactions inserted is equal to namespace number.
        for namespace in 1..=4 {
            for _count in 0..namespace {
                // Generate a random payload length between 4 and 10 bytes
                let payload_len = rng.gen_range(4..=10);
                let payload: Vec<u8> = (0..payload_len).map(|_| rng.r#gen()).collect();

                let txn = Transaction::new(NamespaceId::from(namespace as u32), payload);

                client.connect(None).await;

                let hash = client
                    .post("submit/submit")
                    .body_json(&txn)
                    .unwrap()
                    .send()
                    .await
                    .unwrap();
                assert_eq!(txn.commit(), hash);

                // Wait for a Decide event containing transaction matching the one we sent
                let (height, size) = wait_for_decide_on_handle(&mut events, &txn).await;
                tx_heights.push(height);
                total_transactions += 1;
                *sizes.entry(namespace).or_insert(0) += size;
            }
        }

        let duration = start.elapsed();

        println!("Time elapsed to submit transactions: {duration:?}");

        let last_tx_height = tx_heights.last().unwrap();

        // Decide events fire when consensus decides a block, but the aggregator that backs these
        // endpoints runs as a separate background task. Wait for it to have written rows up to
        // last_tx_height before asserting; otherwise queries can hit a not-yet-aggregated height
        // and 404.
        let aggregator_deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let count = client
                .get::<u64>(&format!("node/transactions/count/{last_tx_height}"))
                .send()
                .await
                .ok();
            if count == Some(total_transactions) {
                break;
            }
            assert!(
                Instant::now() < aggregator_deadline,
                "aggregator did not catch up to height {last_tx_height} (got {count:?}, expected \
                 {total_transactions})"
            );
            sleep(Duration::from_secs(1)).await;
        }

        for namespace in 1..=4 {
            let count = client
                .get::<u64>(&format!("node/transactions/count/namespace/{namespace}"))
                .send()
                .await
                .unwrap();
            assert_eq!(
                count, namespace as u64,
                "Incorrect transaction count for namespace {namespace}: expected {namespace}, got \
                 {count}"
            );

            // check the range endpoint
            let to_endpoint_count = client
                .get::<u64>(&format!(
                    "node/transactions/count/namespace/{namespace}/{last_tx_height}"
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(
                to_endpoint_count, namespace as u64,
                "Incorrect transaction count for range endpoint (to only) for namespace \
                 {namespace}: expected {namespace}, got {to_endpoint_count}"
            );

            // check the range endpoint
            let from_to_endpoint_count = client
                .get::<u64>(&format!(
                    "node/transactions/count/namespace/{namespace}/0/{last_tx_height}"
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(
                from_to_endpoint_count, namespace as u64,
                "Incorrect transaction count for range endpoint (from-to) for namespace \
                 {namespace}: expected {namespace}, got {from_to_endpoint_count}"
            );

            let ns_size = client
                .get::<usize>(&format!("node/payloads/size/namespace/{namespace}"))
                .send()
                .await
                .unwrap();

            let expected_ns_size = *sizes.get(&namespace).unwrap();
            assert_eq!(
                ns_size, expected_ns_size,
                "Incorrect payload size for namespace {namespace}: expected {expected_ns_size}, \
                 got {ns_size}"
            );

            let ns_size_to = client
                .get::<usize>(&format!(
                    "node/payloads/size/namespace/{namespace}/{last_tx_height}"
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(
                ns_size_to, expected_ns_size,
                "Incorrect payload size for namespace {namespace} up to height {last_tx_height}: \
                 expected {expected_ns_size}, got {ns_size_to}"
            );

            let ns_size_from_to = client
                .get::<usize>(&format!(
                    "node/payloads/size/namespace/{namespace}/0/{last_tx_height}"
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(
                ns_size_from_to, expected_ns_size,
                "Incorrect payload size for namespace {namespace} from 0 to height \
                 {last_tx_height}: expected {expected_ns_size}, got {ns_size_from_to}"
            );
        }

        let total_tx_count = client
            .get::<u64>("node/transactions/count")
            .send()
            .await
            .unwrap();
        assert_eq!(
            total_tx_count, total_transactions,
            "Incorrect total transaction count: expected {total_transactions}, got \
             {total_tx_count}"
        );

        let total_payload_size = client
            .get::<usize>("node/payloads/size")
            .send()
            .await
            .unwrap();

        let expected_total_size: usize = sizes.values().copied().sum();
        assert_eq!(
            total_payload_size, expected_total_size,
            "Incorrect total payload size: expected {expected_total_size}, got \
             {total_payload_size}"
        );
    }

    #[apply(sql_data_sources)]
    async fn test_stream_transactions_endpoint<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        // This test submits transactions to a sequencer for multiple namespaces,
        // waits for them to be decided, and then verifies that:
        // 1. All transactions appear in the transaction stream.
        // 2. Each namespace-specific transaction stream only includes the transactions of that namespace.

        let mut rng = thread_rng();

        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");

        let url = format!("http://localhost:{port}").parse().unwrap();
        tracing::info!("Sequencer URL = {url}");
        let client: Client<ClientErr, StaticVersion<0, 1>> = Client::new(url);

        let options = Options::with_port(port).submit(Default::default());
        const NUM_NODES: usize = 2;
        // Initialize storage for each node
        let storage = join_all((0..NUM_NODES).map(|_| D::create_storage())).await;

        let persistence_options: [_; NUM_NODES] = storage
            .iter()
            .map(<D as TestableSequencerDataSource>::persistence_options)
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();

        let network_config = TestConfigBuilder::default().build();

        let config = TestNetworkConfigBuilder::<NUM_NODES, _, _>::with_num_nodes()
            .api_config(D::options(&storage[0], options))
            .network_config(network_config)
            .persistences(persistence_options.clone())
            .build();
        let network = TestNetwork::new(config, TEST_UPGRADE).await;
        let mut events = network.server.event_stream();
        let mut all_transactions = HashMap::new();
        let mut namespace_tx: HashMap<_, HashSet<_>> = HashMap::new();

        // Submit transactions to namespaces 1 through 4

        for namespace in 1..=4 {
            for _count in 0..namespace {
                let payload_len = rng.gen_range(4..=10);
                let payload: Vec<u8> = (0..payload_len).map(|_| rng.r#gen()).collect();

                let txn = Transaction::new(NamespaceId::from(namespace as u32), payload);

                client.connect(None).await;

                let hash = client
                    .post("submit/submit")
                    .body_json(&txn)
                    .unwrap()
                    .send()
                    .await
                    .unwrap();
                assert_eq!(txn.commit(), hash);

                // Wait for a Decide event containing transaction matching the one we sent
                wait_for_decide_on_handle(&mut events, &txn).await;
                // Store transaction for later validation

                all_transactions.insert(txn.commit(), txn.clone());
                namespace_tx.entry(namespace).or_default().insert(txn);
            }
        }

        let mut transactions = client
            .socket("availability/stream/transactions/0")
            .subscribe::<TransactionQueryData<SeqTypes>>()
            .await
            .expect("failed to subscribe to transactions endpoint");

        let mut count = 0;
        while let Some(tx) = transactions.next().await {
            let tx = tx.unwrap();
            let expected = all_transactions
                .get(&tx.transaction().commit())
                .expect("txn not found ");
            assert_eq!(tx.transaction(), expected, "invalid transaction");
            count += 1;

            if count == all_transactions.len() {
                break;
            }
        }

        // Validate namespace-specific stream endpoint

        for (namespace, expected_ns_txns) in &namespace_tx {
            let mut api_namespace_txns = client
                .socket(&format!(
                    "availability/stream/transactions/0/namespace/{namespace}",
                ))
                .subscribe::<TransactionQueryData<SeqTypes>>()
                .await
                .unwrap_or_else(|_| {
                    panic!("failed to subscribe to transactions namespace {namespace}")
                });

            let mut received = HashSet::new();

            while let Some(res) = api_namespace_txns.next().await {
                let tx = res.expect("stream error");
                received.insert(tx.transaction().clone());

                if received.len() == expected_ns_txns.len() {
                    break;
                }
            }

            assert_eq!(
                received, *expected_ns_txns,
                "Mismatched transactions for namespace {namespace}"
            );
        }
    }

    /// Rewards accrue in the v1 tree before 0.4 and in the v2 tree from 0.4 on. The replay checks
    /// every derived root against its header, so this only checks which tree each era filled. The
    /// v1 balances are not queryable: the state loop stores no v1 paths since #4325.
    #[rstest]
    #[case::v3("v3", false)]
    #[case::v4("v4", true)]
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_legacy_reward_tree_updates<D: TestableSqlDataSource>(
        #[values(PhantomData::<Postgres>, PhantomData::<Sqlite>)] _d: PhantomData<D>,

        #[case] chain: &str,
        #[case] fills_v2: bool,
    ) -> anyhow::Result<()> {
        let chain = LegacyChain::load(chain)?;
        let replay = chain.replay::<D>().await?;
        let client = &replay.client;
        let tip = chain.tip();

        let roots: Vec<_> = chain
            .blocks
            .iter()
            .map(|block| block.leaf.header().reward_merkle_tree_root())
            .collect();
        ensure!(
            roots.iter().all(|root| root.is_right() == fills_v2),
            "{} headers commit to the wrong reward tree",
            chain.name
        );
        let reward_blocks = roots.windows(2).filter(|pair| pair[0] != pair[1]).count();
        ensure!(reward_blocks > 0, "{} never paid a reward", chain.name);

        let validators: AuthenticatedValidatorMap = client.get("node/validators/3").send().await?;
        ensure!(!validators.is_empty(), "epoch 3 has validators");
        let mut balances = vec![];
        for validator in validators.keys() {
            let balance = client
                .get::<Option<RewardAmount>>(&format!(
                    "reward-state-v2/reward-balance/{tip}/{validator}"
                ))
                .send()
                .await;
            if fills_v2 {
                balances.push(balance?.unwrap_or_default().0);
            } else {
                // The v2 tree was never written, so there is no proof to answer with.
                match balance {
                    Err(err) if err.status == StatusCode::NOT_FOUND => {},
                    other => bail!(
                        "{}: {validator} v2 balance should be missing, got {other:?}",
                        chain.name
                    ),
                }
            }
        }
        ensure!(
            balances.iter().any(|balance| !balance.is_zero()) == fills_v2,
            "{}: v2 reward balances {balances:?}",
            chain.name
        );
        Ok(())
    }

    #[apply(sql_data_sources)]
    async fn test_only_v2_reward_tree_updates<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        // Rewards accrue in the v2 reward Merkle tree, and the v1 tree stays empty.
        const EPOCH_HEIGHT: u64 = 10;

        let network_config = TestConfigBuilder::default()
            .epoch_height(EPOCH_HEIGHT)
            .build();

        let api_port = reserve_tcp_port().expect("OS should have ephemeral ports available");

        tracing::info!("API PORT = {api_port}");
        const NUM_NODES: usize = 5;

        let (storage, persistence) = node_storage::<D, NUM_NODES>().await;

        let config = TestNetworkConfigBuilder::with_num_nodes()
            .api_config(D::options(
                &storage[0],
                Options::with_port(api_port).catchup(Default::default()),
            ))
            .network_config(network_config)
            .persistences(persistence.clone())
            .build();
        let mut network = TestNetwork::new(config, TEST_UPGRADE).await;

        let mut events = network.peers[2].event_stream();
        // wait for 4 epochs
        wait_for_epochs(&mut events, EPOCH_HEIGHT, 4).await;

        let validated_state = network.server.decided_state().await.unwrap();
        let v1_tree = &validated_state.reward_merkle_tree_v1;
        assert!(
            v1_tree.num_leaves() == 0,
            "v1 reward tree tree is not empty"
        );
        let v2_tree = &validated_state.reward_merkle_tree_v2;
        assert!(v2_tree.num_leaves() > 0, "v2 reward tree tree is empty");

        network.stop_consensus().await;
        Ok(())
    }

    #[apply(sql_data_sources)]
    pub(crate) async fn test_state_cert_query<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        const TEST_EPOCH_HEIGHT: u64 = 10;
        const TEST_EPOCHS: u64 = 5;

        let network_config = TestConfigBuilder::default()
            .epoch_height(TEST_EPOCH_HEIGHT)
            .build();

        let api_port = reserve_tcp_port().expect("OS should have ephemeral ports available");

        tracing::info!("API PORT = {api_port}");
        const NUM_NODES: usize = 2;

        let (storage, persistence) = node_storage::<D, NUM_NODES>().await;

        let config = TestNetworkConfigBuilder::with_num_nodes()
            .api_config(D::options(
                &storage[0],
                Options::with_port(api_port).catchup(Default::default()),
            ))
            .network_config(network_config)
            .persistences(persistence.clone())
            .build();

        let network = TestNetwork::new(config, TEST_UPGRADE).await;
        let mut events = network.server.event_stream();

        // Wait until 5 epochs have passed.
        loop {
            let event = events.next().await.unwrap();
            tracing::info!("Received event from handle: {event:?}");

            if let CoordinatorEvent::NewDecide {
                leaf_infos: leaf_chain,
                ..
            } = event
            {
                println!(
                    "Decide event received: {:?}",
                    leaf_chain.first().unwrap().leaf.height()
                );
                if let Some(first_leaf) = leaf_chain.first() {
                    let height = first_leaf.leaf.height();
                    tracing::info!("Decide event received at height: {height}");

                    if height >= TEST_EPOCHS * TEST_EPOCH_HEIGHT {
                        break;
                    }
                }
            }
        }

        // Connect client.
        let client: Client<ClientErr, StaticVersion<0, 1>> =
            Client::new(format!("http://localhost:{api_port}").parse().unwrap());
        client.connect(Some(Duration::from_secs(10))).await;

        assert_state_certs(&client, 3..=TEST_EPOCHS, TEST_EPOCH_HEIGHT).await;

        // The root gate runs only after a storage miss, so a stored cert is served whatever
        // this node has decided.
        const UNDECIDED_EPOCH: u64 = 1_000_000;
        let persistence = network.server.persistence();
        let cert = persistence
            .get_state_cert_by_epoch(TEST_EPOCHS)
            .await
            .unwrap()
            .expect("the query above stored this cert");
        persistence
            .insert_state_cert(UNDECIDED_EPOCH, cert.clone())
            .await
            .unwrap();
        let served = client
            .get::<StateCertQueryDataV2<SeqTypes>>(&format!(
                "availability/state-cert-v2/{UNDECIDED_EPOCH}"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(served.0, cert);
    }

    /// Light client provers and catching-up nodes still fetch the state certificates of
    /// mainnet's epochs before 0.6, whose blocks only legacy consensus produced.
    #[rstest]
    #[case::v3("v3")]
    #[case::v4("v4")]
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_legacy_state_certs<D: TestableSqlDataSource>(
        #[values(PhantomData::<Postgres>, PhantomData::<Sqlite>)] _d: PhantomData<D>,
        #[case] chain: &str,
    ) -> anyhow::Result<()> {
        let chain = LegacyChain::load(chain)?;
        let replay = chain.replay::<D>().await?;
        let (last_epoch, _) = chain.state_certs.last().unwrap();
        assert_state_certs(&replay.client, 3..=*last_epoch, chain.epoch_height()).await;

        let peers = StatePeers::<SequencerApiVersion>::from_urls(
            vec![replay.url.clone()],
            Default::default(),
            Duration::from_secs(2),
            &NoMetrics,
        );
        for (epoch, cert) in &chain.state_certs {
            ensure!(
                peers.try_fetch_state_cert(0, *epoch).await? == *cert,
                "catchup of the epoch {epoch} state certificate"
            );
        }
        Ok(())
    }

    /// Checks the v1 and v2 state certificates of `epochs` agree, and that each certifies its
    /// epoch root block.
    async fn assert_state_certs(
        client: &Client<ClientErr, StaticVersion<0, 1>>,
        epochs: std::ops::RangeInclusive<u64>,
        epoch_height: u64,
    ) {
        for i in epochs {
            let state_query_data_v2 = client
                .get::<StateCertQueryDataV2<SeqTypes>>(&format!("availability/state-cert-v2/{i}"))
                .send()
                .await
                .unwrap();
            let state_cert_v2 = state_query_data_v2.0.clone();
            tracing::info!("state_cert_v2: {state_cert_v2:?}");
            assert_eq!(state_cert_v2.epoch.u64(), i);
            assert_eq!(
                state_cert_v2.light_client_state.block_height,
                i * epoch_height - 5
            );
            let block_height = state_cert_v2.light_client_state.block_height;

            let header: Header = client
                .get(&format!("availability/header/{block_height}"))
                .send()
                .await
                .unwrap();

            // Headers commit to an auth root from 0.4 on.
            if header.version() >= DRB_AND_HEADER_UPGRADE_VERSION {
                let auth_root = state_cert_v2.auth_root;
                let header_auth_root = header.auth_root().unwrap();
                if auth_root.is_zero() || header_auth_root.is_zero() {
                    panic!("auth root shouldn't be zero");
                }

                assert_eq!(auth_root, header_auth_root, "auth root mismatch");
            }

            let state_query_data_v1 = client
                .get::<StateCertQueryDataV1<SeqTypes>>(&format!("availability/state-cert/{i}"))
                .send()
                .await
                .unwrap();

            let state_cert_v1 = state_query_data_v1.0.clone();
            tracing::info!("state_cert_v1: {state_cert_v1:?}");
            assert_eq!(state_query_data_v1, state_query_data_v2.into());
        }
    }

    /// Test state certificate catchup functionality by simulating a node that falls behind and needs
    /// to catch up. This test starts a 5-node network with epoch height 10, waits for 3 epochs to
    /// pass, then removes and restarts node 0 with a fresh storage. The
    /// restarted node catches up for the missing state certificates.
    #[apply(sql_data_sources)]
    pub(crate) async fn test_state_cert_catchup<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        const EPOCH_HEIGHT: u64 = 10;

        let network_config = TestConfigBuilder::default()
            .epoch_height(EPOCH_HEIGHT)
            .build();

        let api_port = reserve_tcp_port().expect("OS should have ephemeral ports available");

        tracing::info!("API PORT = {api_port}");
        const NUM_NODES: usize = 5;

        let (storage, persistence) = node_storage::<D, NUM_NODES>().await;

        let config = TestNetworkConfigBuilder::with_num_nodes()
            .api_config(D::options(&storage[0], Options::with_port(api_port)))
            .network_config(network_config)
            .persistences(persistence.clone())
            .build();
        let mut network = TestNetwork::new(config, TEST_UPGRADE).await;
        let state = network.genesis_state(0);

        let mut events = network.peers[2].event_stream();
        // Wait until at least 5 epochs have passed
        wait_for_epochs(&mut events, EPOCH_HEIGHT, 3).await;

        // Remove peer 0 and restart it with the query module enabled.
        // Adding an additional node to the test network is not straight forward,
        // as the keys have already been initialized in the config above.
        // So, we remove this node and re-add it using the same index.
        // Await the shutdown so the node's cliquenet listener releases its
        // port before the replacement node binds the same address.
        network.peers.remove(0).shut_down().await;

        let new_storage = D::create_storage().await;
        let new_persistence = <D as TestableSequencerDataSource>::persistence_options(&new_storage);

        let node_0_port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        tracing::info!("node_0_port {node_0_port}");
        let opt = Options::with_port(node_0_port).query_sql(
            Query {
                peers: vec![format!("http://localhost:{api_port}").parse().unwrap()],
                ..Query::test()
            },
            D::tmp_options(&new_storage),
        );
        let node_0 = opt
            .clone()
            .serve(|metrics, consumer, storage, _| {
                let cfg = network.cfg.clone();
                let new_persistence = new_persistence.clone();
                let state = state.clone();
                async move {
                    Ok(cfg
                        .init_node(
                            1,
                            state,
                            new_persistence.clone(),
                            Some(StatePeers::<StaticVersion<0, 1>>::from_urls(
                                vec![format!("http://localhost:{api_port}").parse().unwrap()],
                                Default::default(),
                                Duration::from_secs(2),
                                &NoMetrics,
                            )),
                            storage,
                            &*metrics,
                            test_helpers::STAKE_TABLE_CAPACITY_FOR_TEST,
                            consumer,
                            TEST_UPGRADE,
                            Default::default(),
                        )
                        .await)
                }
                .boxed()
            })
            .await
            .unwrap();
        node_0.start_consensus().await;

        let mut events = node_0.event_stream();
        // Wait until at least 5 epochs have passed
        wait_for_epochs(&mut events, EPOCH_HEIGHT, 5).await;

        let client: Client<ClientErr, StaticVersion<0, 1>> =
            Client::new(format!("http://localhost:{node_0_port}").parse().unwrap());
        client.connect(Some(Duration::from_secs(60))).await;

        for epoch in 3..=5 {
            let state_cert = client
                .get::<StateCertQueryDataV2<SeqTypes>>(&format!(
                    "availability/state-cert-v2/{epoch}"
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(state_cert.0.epoch.u64(), epoch);
        }
    }

    #[apply(sql_data_sources)]
    async fn test_integration_commission_updates<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        const NUM_NODES: usize = 3;
        const EPOCH_HEIGHT: u64 = 10;

        // Use version that supports epochs (V3 or V4)

        let api_port = reserve_tcp_port().expect("OS should have ephemeral ports available");

        // Initialize storage for nodes
        let (storage, persistence) = node_storage::<D, NUM_NODES>().await;

        // Configure test network with epochs
        let network_config = TestConfigBuilder::default()
            .epoch_height(EPOCH_HEIGHT)
            .build();

        // At 0.6 only validators with a registered x25519 key and p2p address are eligible, and
        // only the V3 contract registers them.
        let config = TestNetworkConfigBuilder::<NUM_NODES, _, _>::with_num_nodes()
            .api_config(D::options(&storage[0], Options::with_port(api_port)))
            .network_config(network_config.clone())
            .persistences(persistence.clone())
            .pos_hook(
                DelegationConfig::NoSelfDelegation,
                StakeTableContractVersion::V3,
                TEST_UPGRADE,
            )
            .await
            .unwrap()
            .build();

        let network = TestNetwork::new(config, TEST_UPGRADE).await;
        let contracts = network.contracts.unwrap();
        let st_addr = contracts.address(Contract::StakeTableProxy).unwrap();

        // Update only once epoch 3 has started: by then the stake tables of epochs 3 and 4 are
        // fixed, so both carry the old commissions.
        let mut events = network.peers[0].event_stream();
        wait_for_epochs(&mut events, EPOCH_HEIGHT, 2).await;

        let mut commissions = vec![];
        for (i, (validator, provider)) in
            network_config.validator_providers().into_iter().enumerate()
        {
            let commission = fetch_commission(provider.clone(), st_addr, validator).await?;
            let new_commission = match i {
                0 => 0u16,
                1 => commission.to_evm() + 500u16,
                2 => commission.to_evm() - 100u16,
                _ => unreachable!(),
            }
            .try_into()?;
            commissions.push((validator, commission, new_commission));
            tracing::info!(%validator, %commission, %new_commission, "Update commission");
            update_commission(provider, st_addr, new_commission)
                .await?
                .get_receipt()
                .await?;
        }

        let client: Client<ClientErr, SequencerApiVersion> =
            Client::new(format!("http://localhost:{api_port}").parse().unwrap());
        let commissions_at = async |epoch: u64| {
            let validators = client
                .get::<AuthenticatedValidatorMap>(&format!("node/validators/{epoch}"))
                .send()
                .await
                .expect("validators");
            commissions
                .iter()
                .map(|(val, ..)| validators.get(val).unwrap().commission)
                .collect::<Vec<_>>()
        };
        let old = commissions
            .iter()
            .map(|(_, old_comm, _)| old_comm.to_evm())
            .collect::<Vec<_>>();
        let new = commissions
            .iter()
            .map(|(.., new_comm)| new_comm.to_evm())
            .collect::<Vec<_>>();
        assert_eq!(commissions_at(4).await, old);

        // Which epoch first has all the new commissions depends on when each update finalizes on
        // L1 relative to the epoch roots, so search for it. Epochs in between can mix old and new.
        let mut first_new_epoch = 5;
        loop {
            wait_for_epochs(&mut events, EPOCH_HEIGHT, first_new_epoch - 1).await;
            if commissions_at(first_new_epoch).await == new {
                break;
            }
            first_new_epoch += 1;
            assert!(
                first_new_epoch <= 10,
                "the new commissions never took effect"
            );
        }

        // An epoch's rewards are applied at the last block of the next epoch, so the rewards
        // applied at the end of `first_new_epoch + 1` are the first under the new commissions.
        wait_for_epochs(&mut events, EPOCH_HEIGHT, first_new_epoch + 1).await;
        let last_block_with_old_commissions = EPOCH_HEIGHT * first_new_epoch;
        let block_with_new_commissions = EPOCH_HEIGHT * (first_new_epoch + 1);
        wait_until_block_height(
            &client,
            "reward-state-v2/block-height",
            block_with_new_commissions + 1,
        )
        .await;
        let mut new_amounts = vec![];
        for (val, ..) in commissions {
            let before = client
                .get::<Option<RewardAmount>>(&format!(
                    "reward-state-v2/reward-balance/{last_block_with_old_commissions}/{val}"
                ))
                .send()
                .await?
                .unwrap();
            let after = client
                .get::<Option<RewardAmount>>(&format!(
                    "reward-state-v2/reward-balance/{block_with_new_commissions}/{val}"
                ))
                .send()
                .await?
                .unwrap();
            new_amounts.push(after - before);
        }

        let tolerance = U256::from(10 * EPOCH_HEIGHT).into();
        // validator zero got new new rewards except remainders
        assert!(new_amounts[0] < tolerance);

        // other validators are still receiving rewards
        assert!(new_amounts[1] + new_amounts[2] > tolerance);

        Ok(())
    }

    /// Call `updateNetworkConfig` on one validator and verify the indexer surfaces the new x25519
    /// key and p2p address in the validator map.
    #[apply(sql_data_sources)]
    async fn test_integration_update_fast_finality_network_config<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        // Peers switch to a validator's new key and address as soon as the update lands, and none
        // can reach the updated one at its made-up address, so the others must keep a quorum.
        // The updated validator is cut off from then on, so it is the last node: the test reads
        // the API of node 0 and the events of node 1.
        const NUM_NODES: usize = 4;
        const EPOCH_HEIGHT: u64 = 10;

        let api_port = reserve_tcp_port().expect("OS should have ephemeral ports available");

        let (storage, persistence) = node_storage::<D, NUM_NODES>().await;

        let network_config = TestConfigBuilder::default()
            .epoch_height(EPOCH_HEIGHT)
            .build();

        let config = TestNetworkConfigBuilder::<NUM_NODES, _, _>::with_num_nodes()
            .api_config(D::options(&storage[0], Options::with_port(api_port)))
            .network_config(network_config.clone())
            .persistences(persistence.clone())
            .pos_hook(
                DelegationConfig::EqualAmounts,
                StakeTableContractVersion::V3,
                TEST_UPGRADE,
            )
            .await
            .unwrap()
            .build();

        let network = TestNetwork::new(config, TEST_UPGRADE).await;
        let contracts = network.contracts.unwrap();
        let st_addr = contracts.address(Contract::StakeTableProxy).unwrap();

        let (validator, validator_provider) = network_config
            .validator_providers()
            .into_iter()
            .next_back()
            .unwrap();
        let x25519_key = x25519::Keypair::generate().unwrap().public_key();
        let p2p_addr: NetAddr = "127.0.0.1:9000".parse().unwrap();
        update_network_config(validator_provider, st_addr, x25519_key, p2p_addr.clone())
            .await?
            .get_receipt()
            .await?;

        let current_epoch = network.peers[0]
            .decided_leaf()
            .await
            .epoch(EPOCH_HEIGHT)
            .unwrap();
        let target_epoch = current_epoch.u64() + 3;
        let mut events = network.peers[0].event_stream();
        wait_for_epochs(&mut events, EPOCH_HEIGHT, target_epoch).await;

        let client: Client<ClientErr, SequencerApiVersion> =
            Client::new(format!("http://localhost:{api_port}").parse().unwrap());
        let validators = client
            .get::<AuthenticatedValidatorMap>(&format!("node/validators/{target_epoch}"))
            .send()
            .await
            .expect("validators");
        let v = validators.get(&validator).expect("validator present");
        assert_eq!(v.x25519_key, Some(x25519_key));
        assert_eq!(v.p2p_addr, Some(p2p_addr));

        Ok(())
    }

    /// Mainnet's validators set their x25519 keys and p2p addresses with the V3 stake table
    /// contract, after epochs run on V1 and V2.
    #[apply(sql_data_sources)]
    async fn test_legacy_network_config_update<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        let chain = LegacyChain::load("v4")?;
        let update = chain
            .network_config_update
            .clone()
            .context("the v4 recording registered a network config")?;
        let replay = chain.replay::<D>().await?;
        let last_epoch = chain.last_epoch();
        let validators = |epoch: u64| {
            let client = replay.client.clone();
            async move {
                client
                    .get::<AuthenticatedValidatorMap>(&format!("node/validators/{epoch}"))
                    .send()
                    .await
            }
        };

        // The update reaches the stake table a few epochs after the V3 upgrade in epoch 4.
        let mut first_seen = None;
        // The stake table takes effect in epoch 3.
        for epoch in 3..=last_epoch {
            let validators = validators(epoch).await?;
            ensure!(!validators.is_empty(), "epoch {epoch} has validators");
            let configured = validators
                .values()
                .filter(|v| v.x25519_key.is_some() || v.p2p_addr.is_some())
                .collect::<Vec<_>>();
            if first_seen.is_none() {
                if configured.is_empty() {
                    continue;
                }
                first_seen = Some(epoch);
            }
            let [v] = configured.as_slice() else {
                bail!(
                    "epoch {epoch}: {} validators have a network config",
                    configured.len()
                );
            };
            ensure!(
                v.account == update.validator
                    && v.x25519_key.as_ref() == Some(&update.x25519_key)
                    && v.p2p_addr.as_ref() == Some(&update.p2p_addr),
                "epoch {epoch} shows the recorded network config update, not {v:?}"
            );
        }
        let first_seen = first_seen.context("no epoch shows the network config update")?;
        ensure!(
            first_seen > 4,
            "a V1 or V2 contract registers no network config, but epoch {first_seen} has one"
        );
        Ok(())
    }

    /// Assert the endpoint returns a 2xx status and a valid JSON body.
    async fn assert_json_endpoint(
        http: &reqwest::Client,
        api_port: u16,
        path: &str,
    ) -> anyhow::Result<()> {
        let resp = http
            .get(format!("http://localhost:{api_port}/v1/{path}"))
            .send()
            .await?;
        let status = resp.status();
        assert!(
            status.is_success(),
            "v1/{path}: returned {status}, expected 2xx"
        );
        resp.json::<serde_json::Value>().await?;
        Ok(())
    }

    /// Assert the endpoint returns a well-formed JSON body, without constraining the status.
    /// For routes where an error response is the expected outcome but its exact status is not
    /// part of the contract.
    async fn assert_json_body(
        http: &reqwest::Client,
        api_port: u16,
        path: &str,
    ) -> anyhow::Result<()> {
        http.get(format!("http://localhost:{api_port}/v1/{path}"))
            .send()
            .await?
            .json::<serde_json::Value>()
            .await?;
        Ok(())
    }

    /// Assert the endpoint returns the expected HTTP status code.
    async fn assert_endpoint_status(
        http: &reqwest::Client,
        api_port: u16,
        path: &str,
        expected_status: u16,
    ) -> anyhow::Result<()> {
        let status = http
            .get(format!("http://localhost:{api_port}/v1/{path}"))
            .send()
            .await?
            .status()
            .as_u16();
        assert_eq!(
            status, expected_status,
            "v1/{path}: should return {expected_status}, got {status}"
        );
        Ok(())
    }

    /// Assert the endpoint returns a 2xx status, without requiring a JSON body. Used for
    /// endpoints whose content is not JSON or varies between calls (e.g. live metrics).
    async fn assert_endpoint_ok(
        http: &reqwest::Client,
        api_port: u16,
        path: &str,
    ) -> anyhow::Result<()> {
        let status = http
            .get(format!("http://localhost:{api_port}/v1/{path}"))
            .send()
            .await?
            .status();
        assert!(
            status.is_success(),
            "v1/{path}: returned {status}, expected 2xx"
        );
        Ok(())
    }

    /// Assert an endpoint that fails via `ApiError` returns the expected status and the
    /// `{"Custom":{"message","status"}}` error envelope that existing clients parse.
    async fn assert_error_body(
        http: &reqwest::Client,
        api_port: u16,
        path: &str,
        expected_status: u16,
    ) -> anyhow::Result<()> {
        let resp = http
            .get(format!("http://localhost:{api_port}/v1/{path}"))
            .send()
            .await?;
        let status = resp.status().as_u16();
        let body: serde_json::Value = resp.json().await?;
        assert_eq!(status, expected_status, "v1/{path}: status");
        let custom = body
            .get("Custom")
            .unwrap_or_else(|| panic!("v1/{path}: error body missing Custom envelope: {body}"));
        assert_eq!(
            custom.get("status").and_then(|s| s.as_u64()),
            Some(u64::from(expected_status)),
            "v1/{path}: envelope status: {body}"
        );
        assert!(
            custom.get("message").is_some_and(|m| m.is_string()),
            "v1/{path}: envelope message missing: {body}"
        );
        Ok(())
    }

    /// POST a VBS-binary body and assert the server accepts it.
    ///
    /// VBS (Versioned Binary Serialization) is what production peer-catchup and
    /// `submit-transactions` clients use via `http_client::Request::body_binary`. This helper
    /// catches regressions where the handler accepts only JSON.
    async fn assert_post_binary<B: serde::Serialize>(
        http: &reqwest::Client,
        api_port: u16,
        path: &str,
        body: &B,
    ) -> anyhow::Result<()> {
        use vbs::{BinarySerializer, Serializer, version::StaticVersion};
        let payload = Serializer::<StaticVersion<0, 1>>::serialize(body)?;
        let resp = http
            .post(format!("http://localhost:{api_port}/v1/{path}"))
            .header("Content-Type", "application/octet-stream")
            .header("Accept", "application/octet-stream")
            .body(payload)
            .send()
            .await?;
        let status = resp.status();
        assert!(
            status.is_success(),
            "v1/{path}: binary POST returned {status}, expected 2xx"
        );
        Ok(())
    }

    /// Connect to the WebSocket endpoint, collect up to 10 messages, and assert that at least 2
    /// of them are valid JSON.
    async fn assert_ws_endpoint(api_port: u16, path: &str) -> anyhow::Result<()> {
        use std::time::Duration;

        use futures::StreamExt as _;
        use tokio::time::timeout;
        use tokio_tungstenite::{connect_async, tungstenite::Message};

        let url = format!("ws://localhost:{api_port}/v1/{path}");
        let (mut ws, _) = connect_async(&url).await?;
        let mut messages = Vec::new();
        while messages.len() < 10 {
            match timeout(Duration::from_millis(500), ws.next()).await {
                Ok(Some(Ok(Message::Text(text)))) => {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                        messages.push(v);
                    }
                },
                _ => break,
            }
        }

        assert!(
            messages.len() >= 2,
            "v1/{path}: expected >=2 JSON messages from the stream, got {}",
            messages.len(),
        );
        Ok(())
    }

    /// Same as `assert_ws_endpoint` but exercises the binary (`Accept: application/octet-stream`)
    /// path that our clients use by default. Asserts the server sends `Message::Binary` frames
    /// carrying VBS-encoded payloads.
    async fn assert_ws_endpoint_binary(api_port: u16, path: &str) -> anyhow::Result<()> {
        use std::time::Duration;

        use futures::StreamExt as _;
        use tokio::time::timeout;
        use tokio_tungstenite::{
            connect_async,
            tungstenite::{client::IntoClientRequest, http::HeaderValue, protocol::Message},
        };

        let url = format!("ws://localhost:{api_port}/v1/{path}");
        let mut req = url.as_str().into_client_request()?;
        req.headers_mut().insert(
            "Accept",
            HeaderValue::from_static("application/octet-stream"),
        );
        let (mut ws, _) = connect_async(req).await?;
        let mut frames = Vec::new();
        while frames.len() < 3 {
            match timeout(Duration::from_millis(500), ws.next()).await {
                Ok(Some(Ok(Message::Binary(bytes)))) => frames.push(bytes.to_vec()),
                _ => break,
            }
        }

        assert!(
            !frames.is_empty(),
            "v1/{path}: no binary frames (Accept: application/octet-stream); handler likely \
             always sends text",
        );
        Ok(())
    }

    #[rstest]
    #[case::postgres(PhantomData::<Postgres>)]
    #[case::sqlite(PhantomData::<Sqlite>)]
    #[test_log::test]
    fn test_reward_proof_endpoint<D: TestableSqlDataSource>(#[case] _d: PhantomData<D>) {
        let test = async move {
            const EPOCH_HEIGHT: u64 = 10;
            const NUM_NODES: usize = 5;

            let network_config = TestConfigBuilder::default()
                .epoch_height(EPOCH_HEIGHT)
                .build();

            let api_port = reserve_tcp_port().expect("OS should have ephemeral ports available");
            println!("API PORT = {api_port}");

            let (storage, persistence) = node_storage::<D, NUM_NODES>().await;

            let api_opts = Options::with_port(api_port)
                .catchup(Default::default())
                .config(Default::default())
                .explorer(Default::default());

            let config = TestNetworkConfigBuilder::with_num_nodes()
                .api_config(D::options(&storage[0], api_opts))
                .network_config(network_config.clone())
                .persistences(persistence.clone())
                .build();

            let mut network = TestNetwork::new(config, TEST_UPGRADE).await;

            // wait for 4 epochs
            let mut events = network.server.event_stream();
            wait_for_epochs(&mut events, EPOCH_HEIGHT, 4).await;

            let url = format!("http://localhost:{api_port}").parse().unwrap();
            let client: Client<ClientErr, StaticVersion<0, 1>> = Client::new(url);

            let validated_state = network.server.decided_state().await.unwrap();
            let decided_leaf = network.server.decided_leaf().await;
            // Reward trees are persisted only at epoch boundaries, and rewards are distributed only
            // there, so the last boundary holds the same tree as the decided state.
            let height = decided_leaf.height() / EPOCH_HEIGHT * EPOCH_HEIGHT;

            // Submit two transactions to the same namespace in separate blocks
            // so the namespace-filtered WS stream produces ≥2 messages.
            // Submitting both at once risks the builder batching them into a
            // single block; submitting sequentially (wait between) guarantees
            // different blocks so the second wait_for_decide_on_handle doesn't
            // hang looking for an event that was already consumed by the first.
            let avail_ns = NamespaceId::from(42_u32);
            let avail_tx = Transaction::new(avail_ns, vec![1, 2, 3]);
            network
                .server
                .submit_transaction(avail_tx.clone())
                .await
                .unwrap();
            let (avail_block, _) = wait_for_decide_on_handle(&mut events, &avail_tx).await;

            // Submit the second transaction only after the first is decided,
            // ensuring it lands in a strictly later block.
            let avail_tx2 = Transaction::new(avail_ns, vec![4, 5, 6]);
            network
                .server
                .submit_transaction(avail_tx2.clone())
                .await
                .unwrap();
            wait_for_decide_on_handle(&mut events, &avail_tx2).await;

            wait_until_block_height(&client, "reward-state-v2/block-height", height).await;
            // Wait for the availability query service to index avail_block.
            wait_until_block_height(&client, "node/block-height", avail_block).await;

            // Sample a fee account for the fee-state comparisons below.
            // `validated_state` was captured before the fee-paying blocks above were
            // decided, so its fee tree can still be empty; poll the decided state while
            // consensus is still running (it is frozen after stop_consensus). The
            // decided state can also contain accounts added after `avail_block`, so
            // only accept an account provable at the `avail_block` snapshot queried
            // in the comparisons.
            let sample_start = Instant::now();
            let fee_account = 'fee_account: loop {
                // A node can decide a leaf before it has validated that leaf's state itself.
                let state = network.server.decided_state().await;
                for (addr, _) in state.iter().flat_map(|state| state.fee_merkle_tree.iter()) {
                    if client
                        .get::<MerkleProof<FeeAmount, FeeAccount, Sha3Node, 256>>(&format!(
                            "fee-state/{avail_block}/{addr}"
                        ))
                        .send()
                        .await
                        .is_ok()
                    {
                        break 'fee_account *addr;
                    }
                }
                assert!(
                    sample_start.elapsed() < Duration::from_secs(30),
                    "no fee account provable at avail_block {avail_block} after 30s"
                );
                sleep(Duration::from_millis(500)).await;
            };

            network.stop_consensus().await;

            let http = reqwest::Client::new();

            for (address, _) in validated_state.reward_merkle_tree_v2.iter() {
                let (_, expected_proof) = validated_state
                    .reward_merkle_tree_v2
                    .lookup(*address)
                    .expect_ok()
                    .unwrap();

                let res = client
                    .get::<RewardAccountQueryDataV2>(&format!(
                        "reward-state-v2/proof/{height}/{address}"
                    ))
                    .send()
                    .await
                    .unwrap();

                match res.proof.proof.clone() {
                    RewardMerkleProofV2::Presence(p) => {
                        assert_eq!(
                            p, expected_proof,
                            "Proof mismatch for V2 at {height}, addr={address}"
                        );
                    },
                    other => panic!(
                        "Expected Present proof for V2 at {height}, addr={address}, got {other:?}"
                    ),
                }

                let reward_claim_input = client
                    .get::<RewardClaimInput>(&format!(
                        "reward-state-v2/reward-claim-input/{height}/{address}"
                    ))
                    .send()
                    .await
                    .unwrap();

                assert_eq!(reward_claim_input, res.to_reward_claim_input()?);

                // Behavior relied on by scripts/claim-rewards-loop: an account with no
                // rewards yields 404; any other error status makes the claim loop exit and
                // process-compose tear down the whole demo.
                let absent = alloy::primitives::Address::with_last_byte(0xaa);
                assert!(
                    validated_state
                        .reward_merkle_tree_v2
                        .iter()
                        .all(|(addr, _)| addr.0 != absent),
                    "sentinel address unexpectedly present in reward tree"
                );
                let err = client
                    .get::<RewardClaimInput>(&format!(
                        "reward-state-v2/reward-claim-input/{height}/{absent}"
                    ))
                    .send()
                    .await
                    .unwrap_err();
                assert_matches!(err, ClientErr { status, .. } if status == StatusCode::NOT_FOUND);

                // Smoke-check each per-address endpoint under reward-state-v2.
                assert_json_endpoint(
                    &http,
                    api_port,
                    &format!("reward-state-v2/proof/{height}/{address}"),
                )
                .await?;
                assert_json_endpoint(
                    &http,
                    api_port,
                    &format!("reward-state-v2/reward-claim-input/{height}/{address}"),
                )
                .await?;
                assert_json_endpoint(
                    &http,
                    api_port,
                    &format!("reward-state-v2/reward-balance/{height}/{address}"),
                )
                .await?;
                assert_json_endpoint(
                    &http,
                    api_port,
                    &format!("reward-state-v2/proof/latest/{address}"),
                )
                .await?;
                assert_json_endpoint(
                    &http,
                    api_port,
                    &format!("reward-state-v2/reward-balance/latest/{address}"),
                )
                .await?;

                // The reward-state mount shares its handlers with reward-state-v2 for
                // backwards compatibility, so these two routes hit the same v2-tree-backed
                // handlers as the pair above, just under reward-state.
                assert_json_endpoint(
                    &http,
                    api_port,
                    &format!("reward-state/proof/latest/{address}"),
                )
                .await?;
                assert_json_endpoint(
                    &http,
                    api_port,
                    &format!("reward-state/reward-balance/latest/{address}"),
                )
                .await?;
            }

            let (address, _) = validated_state
                .reward_merkle_tree_v2
                .iter()
                .next()
                .expect("a proof-of-stake network has reward accounts");
            check_reward_state_v2_parity(&client, height, address.0).await;

            assert_json_endpoint(
                &http,
                api_port,
                &format!("reward-state-v2/reward-amounts/{height}/0/1000"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("reward-state-v2/reward-merkle-tree-v2/{height}"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("reward-state/reward-amounts/{height}/0/1000"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("reward-state/reward-merkle-tree-v2/{height}"),
            )
            .await?;

            // Merklized-state `get_path` routes, inherited by both reward mounts from
            // the legacy `hotshot-query-service` merklized-state base routes (mirrors the block-state /
            // fee-state checks below). Nothing in this codebase populates the generic
            // merklized-state tables for the reward trees today; the reward-state modules
            // persist snapshots via the separate `persist_tree`/`load_tree` bincode-blob
            // mechanism instead, so these routes fail in practice. We only assert that both
            // mounts, in both height and commit form, return well-formed JSON.
            let reward_address = validated_state
                .reward_merkle_tree_v2
                .iter()
                .next()
                .map(|(addr, _)| *addr)
                .expect("reward tree should have at least one account");
            let reward_header: Header = client
                .get(&format!("availability/header/{height}"))
                .send()
                .await
                .unwrap();
            let reward_mt_commit = match reward_header.reward_merkle_tree_root() {
                either::Either::Left(commit) => commit.to_string(),
                either::Either::Right(commit) => commit.to_string(),
            };
            for mount in ["reward-state", "reward-state-v2"] {
                assert_json_body(
                    &http,
                    api_port,
                    &format!("{mount}/{height}/{reward_address}"),
                )
                .await?;
                assert_json_body(
                    &http,
                    api_port,
                    &format!("{mount}/commit/{reward_mt_commit}/{reward_address}"),
                )
                .await?;
            }

            // Availability v1 routes.

            // Namespace proof by height
            assert_json_endpoint(
                &http,
                api_port,
                &format!("availability/block/{avail_block}/namespace/{avail_ns}"),
            )
            .await?;

            // Namespace proof by block hash and payload hash
            let avail_header: Header = client
                .get(&format!("availability/header/{avail_block}"))
                .send()
                .await
                .unwrap();
            assert_json_endpoint(
                &http,
                api_port,
                &format!(
                    "availability/block/hash/{}/namespace/{avail_ns}",
                    avail_header.commit()
                ),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!(
                    "availability/block/payload-hash/{}/namespace/{avail_ns}",
                    avail_header.payload_commitment()
                ),
            )
            .await?;

            // Namespace proof range
            assert_json_endpoint(
                &http,
                api_port,
                &format!(
                    "availability/block/{avail_block}/{}/namespace/{avail_ns}",
                    avail_block + 1
                ),
            )
            .await?;

            // State certificate endpoints (epoch 1 is complete after 4 epochs)
            assert_json_endpoint(&http, api_port, "availability/state-cert/1").await?;
            assert_json_endpoint(&http, api_port, "availability/state-cert-v2/1").await?;

            // HotShot availability endpoints: leaf, header, block, payload, vid/common, etc.
            let avail_leaf: LeafQueryData<SeqTypes> = client
                .get(&format!("availability/leaf/{avail_block}"))
                .send()
                .await
                .unwrap();
            let leaf_hash = avail_leaf.hash();
            let block_hash = avail_header.commit();
            let payload_hash = avail_header.payload_commitment();

            // Leaf endpoints
            assert_json_endpoint(&http, api_port, &format!("availability/leaf/{avail_block}"))
                .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("availability/leaf/hash/{leaf_hash}"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("availability/leaf/{avail_block}/{}", avail_block + 1),
            )
            .await?;

            // Header endpoints
            assert_json_endpoint(
                &http,
                api_port,
                &format!("availability/header/{avail_block}"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("availability/header/hash/{block_hash}"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("availability/header/payload-hash/{payload_hash}"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("availability/header/{avail_block}/{}", avail_block + 1),
            )
            .await?;

            // Block endpoints
            assert_json_endpoint(
                &http,
                api_port,
                &format!("availability/block/{avail_block}"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("availability/block/hash/{block_hash}"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("availability/block/payload-hash/{payload_hash}"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("availability/block/{avail_block}/{}", avail_block + 1),
            )
            .await?;

            // Payload endpoints
            assert_json_endpoint(
                &http,
                api_port,
                &format!("availability/payload/{avail_block}"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("availability/payload/hash/{payload_hash}"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("availability/payload/block-hash/{block_hash}"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("availability/payload/{avail_block}/{}", avail_block + 1),
            )
            .await?;

            // VID common endpoints
            assert_json_endpoint(
                &http,
                api_port,
                &format!("availability/vid/common/{avail_block}"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("availability/vid/common/hash/{block_hash}"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("availability/vid/common/payload-hash/{payload_hash}"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("availability/vid/common/{avail_block}/{}", avail_block + 1),
            )
            .await?;

            // Transaction endpoints
            let tx_hash = avail_tx.commit();
            assert_json_endpoint(
                &http,
                api_port,
                &format!("availability/transaction/{avail_block}/0/noproof"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("availability/transaction/hash/{tx_hash}/noproof"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("availability/transaction/{avail_block}/0/proof"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("availability/transaction/hash/{tx_hash}/proof"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("availability/transaction/{avail_block}/0"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("availability/transaction/hash/{tx_hash}"),
            )
            .await?;

            // Block summary endpoints
            assert_json_endpoint(
                &http,
                api_port,
                &format!("availability/block/summary/{avail_block}"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!(
                    "availability/block/summaries/{avail_block}/{}",
                    avail_block + 1
                ),
            )
            .await?;

            // Limits endpoint (static response)
            assert_json_endpoint(&http, api_port, "availability/limits").await?;

            // Cert2 endpoint: a cert2 is stored only at the newest leaf of each decide, so
            // scan from `avail_block` for one. Every other height has none.
            let tip = client.get::<u64>("node/block-height").send().await?;
            let mut cert2_height = None;
            for height in avail_block..tip {
                let status = http
                    .get(format!(
                        "http://localhost:{api_port}/v1/availability/cert2/{height}"
                    ))
                    .send()
                    .await?
                    .status()
                    .as_u16();
                match status {
                    200 => {
                        cert2_height = Some(height);
                        break;
                    },
                    404 => {},
                    _ => panic!("v1/availability/cert2/{height}: returned {status}"),
                }
            }
            let cert2_height =
                cert2_height.with_context(|| format!("no cert2 stored in {avail_block}..{tip}"))?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("availability/cert2/{cert2_height}"),
            )
            .await?;

            // WebSocket streaming endpoints.
            //
            // For unfiltered streams, start 10 blocks before avail_block so there are at
            // least 10 committed blocks ready to stream (consensus has already stopped).
            // For namespace-filtered streams, start at avail_block where the two submitted
            // transactions were included, giving >=2 matching messages.
            let ws_start = avail_block.saturating_sub(10);
            assert_ws_endpoint(api_port, &format!("availability/stream/leaves/{ws_start}")).await?;
            assert_ws_endpoint(api_port, &format!("availability/stream/headers/{ws_start}"))
                .await?;
            assert_ws_endpoint(api_port, &format!("availability/stream/blocks/{ws_start}")).await?;
            assert_ws_endpoint(
                api_port,
                &format!("availability/stream/payloads/{ws_start}"),
            )
            .await?;
            assert_ws_endpoint(
                api_port,
                &format!("availability/stream/vid/common/{ws_start}"),
            )
            .await?;
            assert_ws_endpoint(
                api_port,
                &format!("availability/stream/transactions/{ws_start}"),
            )
            .await?;
            // Namespace-filtered streams: start at avail_block; two transactions were
            // submitted so the stream produces ≥2 messages.
            assert_ws_endpoint(
                api_port,
                &format!("availability/stream/transactions/{avail_block}/namespace/{avail_ns}"),
            )
            .await?;
            assert_ws_endpoint(
                api_port,
                &format!("availability/stream/blocks/{avail_block}/namespace/{avail_ns}"),
            )
            .await?;

            // Our clients default to `Accept: application/octet-stream`, so the server must
            // emit `Message::Binary` (VBS-encoded) frames on that path. Verify it does so
            // on a representative stream.
            assert_ws_endpoint_binary(api_port, &format!("availability/stream/leaves/{ws_start}"))
                .await?;

            // Merklized state endpoints (block-state and fee-state). Wait for
            // the backend to have indexed the snapshot we'll query.
            wait_until_block_height(&client, "block-state/block-height", avail_block).await;
            wait_until_block_height(&client, "fee-state/block-height", avail_block).await;

            // block-state/block-height and fee-state/block-height (latest
            // height for which merklized state is available).
            assert_json_endpoint(&http, api_port, "block-state/block-height").await?;
            assert_json_endpoint(&http, api_port, "fee-state/block-height").await?;

            // block-state path by height: the merkle tree at height H
            // contains the headers of blocks [0, H), so a valid key is H-1.
            assert_json_endpoint(
                &http,
                api_port,
                &format!(
                    "block-state/{avail_block}/{}",
                    avail_block.saturating_sub(1)
                ),
            )
            .await?;

            // block-state path by commit. Use the tree commitment from
            // the header at avail_block.
            let block_mt_commit = avail_header.block_merkle_tree_root().to_string();
            assert_json_endpoint(
                &http,
                api_port,
                &format!(
                    "block-state/commit/{block_mt_commit}/{}",
                    avail_block.saturating_sub(1)
                ),
            )
            .await?;

            // fee-state path by height for a known fee account (sampled above while
            // consensus was running), and fee-balance/latest for the same account.
            assert_json_endpoint(
                &http,
                api_port,
                &format!("fee-state/{avail_block}/{fee_account}"),
            )
            .await?;
            let fee_mt_commit = avail_header.fee_merkle_tree_root().to_string();
            assert_json_endpoint(
                &http,
                api_port,
                &format!("fee-state/commit/{fee_mt_commit}/{fee_account}"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("fee-state/fee-balance/latest/{fee_account}"),
            )
            .await?;

            // Status endpoints. Block height and success rate are stable since consensus is
            // stopped; time-since-last-decide and metrics vary by wall-clock so we only
            // check for a 2xx.
            assert_json_endpoint(&http, api_port, "status/block-height").await?;
            assert_json_endpoint(&http, api_port, "status/success-rate").await?;
            assert_endpoint_ok(&http, api_port, "status/time-since-last-decide").await?;
            assert_endpoint_ok(&http, api_port, "status/metrics").await?;

            // Config endpoints. /runtime returns 404 because no PublicNodeConfig was
            // configured for this test.
            assert_json_endpoint(&http, api_port, "config/hotshot").await?;
            assert_json_endpoint(&http, api_port, "config/env").await?;
            assert_endpoint_status(&http, api_port, "config/runtime", 404).await?;

            // Node endpoints.
            assert_json_endpoint(&http, api_port, "node/block-height").await?;
            assert_json_endpoint(&http, api_port, "node/transactions/count").await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("node/transactions/count/{avail_block}"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("node/transactions/count/0/{avail_block}"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("node/transactions/count/namespace/{avail_ns}"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("node/transactions/count/namespace/{avail_ns}/{avail_block}"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("node/transactions/count/namespace/{avail_ns}/0/{avail_block}"),
            )
            .await?;

            assert_json_endpoint(&http, api_port, "node/payloads/size").await?;
            assert_json_endpoint(&http, api_port, "node/payloads/total-size").await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("node/payloads/size/{avail_block}"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("node/payloads/size/0/{avail_block}"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("node/payloads/size/namespace/{avail_ns}"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("node/payloads/size/namespace/{avail_ns}/{avail_block}"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("node/payloads/size/namespace/{avail_ns}/0/{avail_block}"),
            )
            .await?;

            assert_json_endpoint(&http, api_port, &format!("node/vid/share/{avail_block}")).await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("node/vid/share/hash/{block_hash}"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("node/vid/share/payload-hash/{payload_hash}"),
            )
            .await?;

            assert_json_endpoint(&http, api_port, "node/sync-status").await?;
            assert_json_endpoint(&http, api_port, "node/limits").await?;

            // Header window: cover all three start variants (time, height, hash). `end` is
            // an exclusive Unix-second cutoff; using the block's own timestamp + 1 yields
            // a deterministic single-block window.
            let avail_ts = avail_header.timestamp();
            assert_json_endpoint(
                &http,
                api_port,
                &format!("node/header/window/{avail_ts}/{}", avail_ts + 1),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("node/header/window/from/{avail_block}/{}", avail_ts + 1),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("node/header/window/from/hash/{block_hash}/{}", avail_ts + 1),
            )
            .await?;

            assert_json_endpoint(&http, api_port, "node/stake-table/current").await?;
            assert_json_endpoint(&http, api_port, "node/stake-table/1").await?;
            assert_json_endpoint(&http, api_port, "node/da-stake-table/current").await?;
            assert_json_endpoint(&http, api_port, "node/da-stake-table/1").await?;

            assert_json_endpoint(&http, api_port, "node/validators/1").await?;
            assert_json_endpoint(&http, api_port, "node/all-validators/1/0/100").await?;

            assert_json_endpoint(&http, api_port, "node/participation/proposal/current").await?;
            assert_json_endpoint(&http, api_port, "node/participation/proposal/1").await?;
            assert_json_endpoint(&http, api_port, "node/participation/vote/current").await?;
            assert_json_endpoint(&http, api_port, "node/participation/vote/1").await?;

            assert_json_endpoint(&http, api_port, "node/block-reward").await?;
            assert_json_endpoint(&http, api_port, "node/block-reward/epoch/1").await?;

            assert_json_endpoint(&http, api_port, "node/oldest-block").await?;
            assert_json_endpoint(&http, api_port, "node/oldest-leaf").await?;

            // Catchup endpoints. View number and height for in-memory state aren't readily
            // available after stopping consensus, so we check error semantics on
            // intentionally invalid lookups and the deprecated routes.
            let decided_view = decided_leaf.view_number().u64();
            assert_json_endpoint(
                &http,
                api_port,
                &format!("catchup/{height}/{decided_view}/blocks"),
            )
            .await?;
            // chain-config: a malformed TaggedBase64 commitment (bad checksum) parses-fails
            // on the request path and yields 400.
            assert_endpoint_status(
                &http,
                api_port,
                "catchup/chain-config/CHAINCONFIG~AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
                400,
            )
            .await?;
            // leafchain: undecided height returns 404 from both.
            assert_endpoint_status(&http, api_port, "catchup/999999/leafchain", 404).await?;
            // cert2: missing cert returns 404.
            assert_endpoint_status(&http, api_port, "catchup/999999/cert2", 404).await?;
            // Deprecated catchup routes still respond 404.
            assert_endpoint_status(&http, api_port, "catchup/1/reward-amounts/100/0", 404).await?;

            // Production peer-catchup posts VBS-binary bodies via http-client.
            // Exercise the bulk-account POST endpoints in that exact wire format so any
            // regression to "JSON-only body" is caught here.
            // Reuse the account sampled above; `validated_state.fee_merkle_tree` was
            // captured before the fee-paying blocks and can be empty.
            assert_post_binary(
                &http,
                api_port,
                &format!("catchup/{height}/{decided_view}/accounts"),
                &vec![fee_account],
            )
            .await?;
            // reward-accounts V1 takes a Vec<RewardAccountV1>. We send empty since the V2
            // tree may not have V1-shaped entries in this test, but the wire format is what
            // we're validating.
            assert_post_binary(
                &http,
                api_port,
                &format!("catchup/{height}/{decided_view}/reward-accounts"),
                &Vec::<espresso_types::v0_3::RewardAccountV1>::new(),
            )
            .await?;

            // State signature: missing heights should 404.
            assert_endpoint_status(&http, api_port, "state-signature/block/999999", 404).await?;

            // Error bodies for endpoints that fail via `ApiError` must keep the
            // `{"Custom":{"message","status"}}` JSON envelope that existing clients parse.
            // Availability endpoints (`availability/leaf/...`, etc.) are excluded because
            // they use per-endpoint error variants like `{"FetchLeaf":{...}}`; their status
            // codes are still checked by `assert_endpoint_status` above.
            assert_error_body(&http, api_port, "catchup/999999/cert2", 404).await?;
            assert_error_body(&http, api_port, "catchup/999999/leafchain", 404).await?;
            assert_error_body(&http, api_port, "state-signature/block/999999", 404).await?;

            // Explorer endpoints.
            assert_json_endpoint(&http, api_port, "explorer/explorer-summary").await?;
            assert_json_endpoint(&http, api_port, &format!("explorer/block/{avail_block}")).await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("explorer/block/hash/{block_hash}"),
            )
            .await?;
            assert_json_endpoint(&http, api_port, "explorer/blocks/latest/10").await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("explorer/blocks/{avail_block}/10"),
            )
            .await?;
            assert_json_endpoint(&http, api_port, "explorer/transactions/latest/10").await?;

            // Explorer errors keep their status: missing objects are 404 and unsupported
            // search tags are 400, while a search that finds nothing is an empty result.
            assert_error_body(&http, api_port, "explorer/block/999999", 404).await?;
            assert_error_body(&http, api_port, "explorer/transaction/999999/0", 404).await?;
            assert_error_body(
                &http,
                api_port,
                &format!("explorer/search/{leaf_hash}"),
                400,
            )
            .await?;
            let unknown_block = tagged_base64::TaggedBase64::new("BLOCK", &[0; 32])?;
            let search: serde_json::Value = http
                .get(format!(
                    "http://localhost:{api_port}/v1/explorer/search/{unknown_block}"
                ))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            assert_eq!(
                search["search_results"],
                serde_json::json!({"blocks": [], "transactions": []})
            );

            // Light-client endpoints. Use the same block we used for availability tests.
            assert_json_endpoint(&http, api_port, &format!("light-client/leaf/{avail_block}"))
                .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("light-client/leaf/hash/{leaf_hash}"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("light-client/payload/{avail_block}"),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!("light-client/payload/{avail_block}/{}", avail_block + 1),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!(
                    "light-client/namespace/{avail_block}/{}",
                    u64::from(avail_ns)
                ),
            )
            .await?;
            assert_json_endpoint(
                &http,
                api_port,
                &format!(
                    "light-client/namespace/{avail_block}/{}/{}",
                    avail_block + 1,
                    u64::from(avail_ns)
                ),
            )
            .await?;

            // Regression: an oversized range on the plural namespaces route must return
            // 400 Bad Request (the status carried by the query-service error), not 500.
            let encoded_ns = tagged_base64::TaggedBase64::new(
                ::light_client::client::NAMESPACES_PARAM_TAG,
                &serde_json::to_vec(&vec![u64::from(avail_ns)])?,
            )?;
            assert_endpoint_status(
                &http,
                api_port,
                &format!(
                    "light-client/namespaces/{avail_block}/{}/{encoded_ns}",
                    avail_block + 200
                ),
                400,
            )
            .await?;

            // Token endpoints.
            assert_json_endpoint(&http, api_port, "token/total-minted-supply").await?;
            assert_json_endpoint(&http, api_port, "token/circulating-supply").await?;
            assert_json_endpoint(&http, api_port, "token/circulating-supply-ethereum").await?;
            assert_json_endpoint(&http, api_port, "token/total-issued-supply").await?;
            assert_json_endpoint(&http, api_port, "token/total-reward-distributed").await?;

            // HTTP status codes for common failure cases that clients depend on.

            // Requesting a leaf far ahead of the chain tip times out and returns
            // 404 Not Found.
            assert_endpoint_status(&http, api_port, "availability/leaf/999999", 404).await?;

            // Requesting a block range that exceeds the per-request limit
            // returns 400 Bad Request.
            assert_endpoint_status(
                &http,
                api_port,
                &format!("availability/block/{avail_block}/{}", avail_block + 200),
                400,
            )
            .await?;

            // Requesting a namespace proof range that exceeds the limit also
            // returns 400 Bad Request.
            assert_endpoint_status(
                &http,
                api_port,
                &format!(
                    "availability/block/{avail_block}/{}/namespace/{avail_ns}",
                    avail_block + 200
                ),
                400,
            )
            .await?;

            anyhow::Ok(())
        };

        // `block_on` polls the future on the *calling* thread. The default test thread stack is
        // 2 MiB on Linux, which isn't enough for this test's large async state machine. We spawn
        // a fresh thread with 32 MiB and run the tokio runtime there instead.
        std::thread::Builder::new()
            .stack_size(32 * 1024 * 1024)
            .spawn(move || {
                tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(test)
                    .unwrap()
            })
            .unwrap()
            .join()
            .unwrap()
    }

    #[apply(sql_data_sources)]
    async fn test_all_validators_endpoint<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        const EPOCH_HEIGHT: u64 = 20;

        let network_config = TestConfigBuilder::default()
            .epoch_height(EPOCH_HEIGHT)
            .build();

        let api_port = reserve_tcp_port().expect("OS should have ephemeral ports available");

        const NUM_NODES: usize = 5;

        let (storage, persistence) = node_storage::<D, NUM_NODES>().await;

        let config = TestNetworkConfigBuilder::with_num_nodes()
            .api_config(D::options(&storage[0], Options::with_port(api_port)))
            .network_config(network_config)
            .persistences(persistence.clone())
            .build();

        let network = TestNetwork::new(config, TEST_UPGRADE).await;
        let client: Client<ClientErr, SequencerApiVersion> =
            Client::new(format!("http://localhost:{api_port}").parse().unwrap());

        let err = client
            .get::<Vec<RegisteredValidator<BLSPubKey>>>("node/all-validators/1/0/1001")
            .header("Accept", "application/json")
            .send()
            .await
            .unwrap_err();

        assert_matches!(err, ClientErr { status, message} if
                status == StatusCode::BAD_REQUEST
                && message.contains("Limit cannot be greater than 1000")
        );

        // Wait for the chain to progress beyond epoch 3
        let mut events = network.peers[0].event_stream();
        wait_for_epochs(&mut events, EPOCH_HEIGHT, 3).await;

        // Verify that there are no validators for epoch # 1 and epoch # 2
        {
            client
                .get::<Vec<RegisteredValidator<BLSPubKey>>>("node/all-validators/1/0/100")
                .send()
                .await
                .unwrap()
                .is_empty();

            client
                .get::<Vec<RegisteredValidator<BLSPubKey>>>("node/all-validators/2/0/100")
                .send()
                .await
                .unwrap()
                .is_empty();
        }

        // Get the epoch # 3 validators
        let validators = client
            .get::<Vec<RegisteredValidator<BLSPubKey>>>("node/all-validators/3/0/100")
            .send()
            .await
            .expect("validators");

        assert!(!validators.is_empty());

        Ok(())
    }

    #[apply(sql_data_sources)]
    async fn test_reward_accounts_catchup_endpoint<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        const EPOCH_HEIGHT: u64 = 10;
        const NUM_NODES: usize = 3;

        let network_config = TestConfigBuilder::default()
            .epoch_height(EPOCH_HEIGHT)
            .build();

        let api_port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        println!("API PORT = {api_port}");

        let (storage, persistence) = node_storage::<D, NUM_NODES>().await;

        let config = TestNetworkConfigBuilder::with_num_nodes()
            .api_config(D::options(
                &storage[0],
                Options::with_port(api_port).catchup(Default::default()),
            ))
            .network_config(network_config)
            .persistences(persistence.clone())
            .build();

        let mut network = TestNetwork::new(config, TEST_UPGRADE).await;

        let client: Client<ClientErr, StaticVersion<0, 1>> =
            Client::new(format!("http://localhost:{api_port}").parse().unwrap());

        client.connect(None).await;

        let mut events = network.server.event_stream();
        wait_for_epochs(&mut events, EPOCH_HEIGHT, 3).await;

        network.stop_consensus().await;
        // Reward trees are stored only at epoch boundaries, the only blocks that change them.
        let height = network.server.decided_leaf().await.height() / EPOCH_HEIGHT * EPOCH_HEIGHT;
        wait_until_block_height(&client, "reward-state-v2/block-height", height).await;

        let err = client
            .get::<Vec<(RewardAccountV2, RewardAmount)>>(&format!(
                "reward-state-v2/reward-amounts/{height}/0/10001"
            ))
            .send()
            .await
            .unwrap_err();

        assert_matches!(err, ClientErr { status, .. } if
            status == StatusCode::BAD_REQUEST

        );

        let mut expected: Vec<_> = network
            .server
            .decided_state()
            .await
            .unwrap()
            .reward_merkle_tree_v2
            .iter()
            .map(|(addr, amt)| (*addr, *amt))
            .collect();
        // Results are sorted by account address descending
        expected.sort_by_key(|(acct, _)| std::cmp::Reverse(*acct));

        tracing::info!("expected accounts = {expected:?}");
        let limit = expected.len().min(10_000) as u64;
        let offset = 0u64;
        let expected: Vec<_> = expected.into_iter().take(limit as usize).collect();

        let res = client
            .get::<Vec<(RewardAccountV2, RewardAmount)>>(&format!(
                "reward-state-v2/reward-amounts/{height}/{offset}/{limit}"
            ))
            .send()
            .await
            .unwrap();

        assert_eq!(res, expected);

        Ok(())
    }

    #[apply(sql_data_sources)]
    async fn test_namespace_query_compat<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        // Number of nodes running in the test network.
        const NUM_NODES: usize = 5;

        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let url: Url = format!("http://localhost:{port}").parse().unwrap();

        // At 0.6 the query service gets decided payloads and VID from the DA proposals and VID
        // shares in consensus storage, so the nodes need real persistence.
        let (storage, persistence) = node_storage::<D, NUM_NODES>().await;

        let test_config = TestConfigBuilder::default().build();
        let config = TestNetworkConfigBuilder::<NUM_NODES, _, _>::with_num_nodes()
            .api_config(D::options(&storage[0], Options::with_port(port)))
            .persistences(persistence)
            .catchups(std::array::from_fn(|_| {
                StatePeers::<SequencerApiVersion>::from_urls(
                    vec![url.clone()],
                    Default::default(),
                    Duration::from_secs(2),
                    &NoMetrics,
                )
            }))
            .network_config(test_config)
            .build();

        let mut network = TestNetwork::new(config, TEST_UPGRADE).await;
        let mut events = network.server.event_stream();

        // Submit a transaction.
        let ns = NamespaceId::from(10_000u64);
        let tx = Transaction::new(ns, vec![1, 2, 3]);
        network.server.submit_transaction(tx.clone()).await.unwrap();
        let block = wait_for_decide_on_handle(&mut events, &tx).await.0;

        // Check namespace proof queries.
        let client: Client<ClientErr, StaticVersion<0, 1>> = Client::new(url);
        client.connect(None).await;

        let (header, common): (Header, VidCommonQueryData<SeqTypes>) = try_join!(
            client.get(&format!("availability/header/{block}")).send(),
            client
                .get(&format!("availability/vid/common/{block}"))
                .send()
        )
        .unwrap();

        // The latest version of the API (whether we specifically ask for v1 or let the redirect
        // occur) will give us a namespace proof no matter which VID version is in use.
        for api_ver in ["/v1", ""] {
            tracing::info!("test namespace API version: {api_ver}");

            let ns_proof: NamespaceProofQueryData = client
                .get(&format!(
                    "{api_ver}/availability/block/{block}/namespace/{ns}"
                ))
                .send()
                .await
                .unwrap();
            let proof = ns_proof.proof.as_ref().unwrap();
            assert!(matches!(proof, NsProof::V2(..)));
            let (txs, ns_from_proof) = proof
                .verify(
                    header.ns_table(),
                    &header.payload_commitment(),
                    common.common(),
                )
                .unwrap();
            assert_eq!(ns_from_proof, ns);
            assert_eq!(txs, ns_proof.transactions);
            assert_eq!(txs, std::slice::from_ref(&tx));

            // Test range endpoint.
            let ns_proofs: Vec<NamespaceProofQueryData> = client
                .get(&format!(
                    "{api_ver}/availability/block/{}/{}/namespace/{ns}",
                    block,
                    block + 1
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(&ns_proofs, std::slice::from_ref(&ns_proof));

            // Any API version can correctly tell us that the namespace does not exist.
            let ns_proof: NamespaceProofQueryData = client
                .get(&format!(
                    "{api_ver}/availability/block/{}/namespace/{ns}",
                    block - 1
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(ns_proof.proof, None);
            assert_eq!(ns_proof.transactions, vec![]);

            // Test streaming.
            let mut proofs = client
                .socket(&format!(
                    "{api_ver}/availability/stream/blocks/0/namespace/{ns}"
                ))
                .subscribe()
                .await
                .unwrap();
            for i in 0.. {
                tracing::info!(i, "stream proof");
                let proof: NamespaceProofQueryData = proofs.next().await.unwrap().unwrap();
                if proof.proof.is_none() {
                    tracing::info!("waiting for non-trivial proof from stream");
                    continue;
                }
                assert_eq!(&proof.transactions, std::slice::from_ref(&tx));
                break;
            }
        }

        network.server.shut_down().await;
    }

    /// Rollups still fetch their namespaces from mainnet blocks before 0.6, proven with ADVZ
    /// before 0.3 and AvidM after.
    #[rstest]
    #[case::v2_v3("v2-v3")]
    #[case::v4("v4")]
    #[case::v5("v5")]
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_legacy_namespace_proofs<D: TestableSqlDataSource>(
        #[values(PhantomData::<Postgres>, PhantomData::<Sqlite>)] _d: PhantomData<D>,
        #[case] chain: &str,
    ) -> anyhow::Result<()> {
        let chain = LegacyChain::load(chain)?;
        let replay = chain.replay::<D>().await?;
        let versions = chain.blocks[1..]
            .iter()
            .map(|block| block.leaf.header().version())
            .collect::<HashSet<_>>();
        // Proving every block of the 1001-block upgrade chain takes too long.
        let sampled = versions.iter().flat_map(|version| {
            chain
                .blocks
                .iter()
                .filter(move |block| block.leaf.header().version() == *version)
                .take(25)
        });
        let mut proven = HashSet::new();
        for recorded in sampled {
            let header = recorded.leaf.header();
            let height = header.height();
            for ns in [101u64, 102].map(NamespaceId::from) {
                let res: NamespaceProofQueryData = replay
                    .client
                    .get(&format!("availability/block/{height}/namespace/{ns}"))
                    .send()
                    .await?;
                let Some(proof) = &res.proof else {
                    ensure!(
                        header.ns_table().find_ns_id(&ns).is_none() && res.transactions.is_empty(),
                        "no proof of namespace {ns} in block {height}"
                    );
                    continue;
                };
                assert_ns_proof_matches_version(proof, header.version());
                let (txs, proven_ns) = proof
                    .verify(
                        header.ns_table(),
                        &header.payload_commitment(),
                        recorded.vid_common.common(),
                    )
                    .with_context(|| format!("namespace {ns} of block {height}"))?;
                ensure!(
                    proven_ns == ns && !txs.is_empty() && txs == res.transactions,
                    "namespace {ns} of block {height} proves its transactions"
                );
                proven.insert(header.version());
            }

            let cert2 = replay
                .client
                .get::<serde_json::Value>(&format!("availability/cert2/{height}"))
                .send()
                .await;
            ensure!(
                matches!(&cert2, Err(err) if err.status == StatusCode::NOT_FOUND),
                "legacy block {height} has a cert2: {cert2:?}"
            );
        }
        ensure!(proven == versions, "proved {proven:?} of {versions:?}");
        Ok(())
    }

    /// ADVZ proves namespaces before 0.3, AvidM until 0.6 and AvidmGf2 from then on.
    fn assert_ns_proof_matches_version(proof: &NsProof, version: Version) {
        match proof {
            NsProof::V0(..) => assert!(version < EPOCH_VERSION, "{version}"),
            NsProof::V1(..) => assert!(
                (EPOCH_VERSION..NEW_PROTOCOL_VERSION).contains(&version),
                "{version}"
            ),
            NsProof::V2(..) => assert!(version >= NEW_PROTOCOL_VERSION, "{version}"),
            NsProof::V1IncorrectEncoding(..) => panic!("honest blocks are encoded correctly"),
        }
    }

    /// Verify the light client leaf, header, and payload proofs at each height
    /// against the ground truth captured from the availability streams.
    ///
    /// Only checks that proofs verify, not which `FinalityProof` variant they
    /// use
    async fn check_light_client_proofs(
        client: &Client<ClientErr, StaticVersion<0, 1>>,
        actual_leaves: &[LeafQueryData<SeqTypes>],
        actual_blocks: &[BlockQueryData<SeqTypes>],
        heights: impl IntoIterator<Item = u64>,
        epoch_height: u64,
    ) {
        let quorum = EpochChangeQuorum::new(epoch_height);
        for i in heights {
            let leaf = &actual_leaves[i as usize];
            let block = &actual_blocks[i as usize];
            let version = leaf.header().version();
            tracing::info!(i, %version, "check light client proofs");

            // Get the same leaf proof by various IDs.
            let proofs = try_join_all(
                [
                    format!("light-client/leaf/{i}"),
                    format!("light-client/leaf/hash/{}", leaf.hash()),
                    format!("light-client/leaf/block-hash/{}", leaf.block_hash()),
                ]
                .into_iter()
                .map(|path| async move {
                    tracing::info!(i, path, "fetch leaf proof");
                    let proof = client.get::<LeafProof>(&path).send().await?;
                    Ok::<_, anyhow::Error>((path, proof))
                }),
            )
            .await
            .unwrap();

            // Check proofs against the expected leaf.
            for (path, proof) in proofs {
                tracing::info!(i, path, "check leaf proof");
                assert_eq!(
                    proof
                        .verify(LeafProofHint::Quorum(&quorum))
                        .await
                        .unwrap_or_else(|err| panic!("{path}: proof failed to verify: {err:#}")),
                    *leaf
                );
            }

            // Get the corresponding header.
            let root_height = i + 1;
            let root = actual_leaves[root_height as usize].header();
            let proofs = try_join_all(
                [
                    format!("light-client/header/{root_height}/{i}"),
                    format!(
                        "light-client/header/{root_height}/hash/{}",
                        leaf.block_hash()
                    ),
                ]
                .into_iter()
                .map(|path| async move {
                    tracing::info!(i, path, "fetch header proof");
                    let proof = client.get::<HeaderProof>(&path).send().await?;
                    Ok::<_, anyhow::Error>((path, proof))
                }),
            )
            .await
            .unwrap();
            for (path, proof) in proofs {
                tracing::info!(i, path, "check header proof");
                assert_eq!(
                    proof.verify_ref(root.block_merkle_tree_root()).unwrap(),
                    leaf.header()
                );
            }

            // Get the corresponding payload.
            let proof = client
                .get::<PayloadProof>(&format!("light-client/payload/{i}"))
                .send()
                .await
                .unwrap();
            assert_eq!(proof.verify(leaf.header()).unwrap(), *block.payload());
        }
    }

    /// Check the light client stake table endpoint: replaying `first_epoch + 2`
    /// reproduces the validator set loaded from storage, and an earlier epoch
    /// is a `BAD_REQUEST`.
    async fn check_light_client_stake_table(
        client: &Client<ClientErr, StaticVersion<0, 1>>,
        storage: &impl SequencerPersistence,
        first_epoch: EpochNumber,
    ) {
        let events: Vec<StakeTableEvent> = client
            .get(&format!("light-client/stake-table/{}", first_epoch + 2))
            .send()
            .await
            .unwrap();
        let mut state_from_events = StakeTableState::default();
        for event in events {
            state_from_events.apply_event(event).unwrap().unwrap();
        }
        assert_eq!(
            state_from_events.into_validators(),
            storage
                .load_all_validators(first_epoch + 2, 0, 1_000_000)
                .await
                .unwrap()
                .into_iter()
                .map(|v| (v.account, v))
                .collect::<RegisteredValidatorMap>()
        );

        // Querying for a stake table before the first real epoch is an error.
        let err = client
            .get::<Vec<StakeTableEvent>>(&format!("light-client/stake-table/{}", first_epoch + 1))
            .send()
            .await
            .unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
    }

    #[apply(sql_data_sources)]
    async fn test_light_client_completeness<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        // Run through two epoch changes, then check that we are able to get a correct light client
        // proof for every finalized leaf.

        const NUM_NODES: usize = 1;
        const EPOCH_HEIGHT: u64 = 50;

        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let url: Url = format!("http://localhost:{port}").parse().unwrap();

        let test_config = TestConfigBuilder::default()
            .epoch_height(EPOCH_HEIGHT)
            .epoch_start_block(0)
            // No transactions here, so this sets the seconds per block, and the
            // test is bound by block count.
            .builder_timeout(Duration::from_millis(250))
            .build();

        let (storage, persistence) = node_storage::<D, NUM_NODES>().await;

        let config = TestNetworkConfigBuilder::<NUM_NODES, _, _>::with_num_nodes()
            .api_config(D::options(&storage[0], Options::with_port(port)))
            .persistences(persistence.clone())
            .catchups(std::array::from_fn(|_| {
                StatePeers::<SequencerApiVersion>::from_urls(
                    vec![url.clone()],
                    Default::default(),
                    Duration::from_secs(2),
                    &NoMetrics,
                )
            }))
            .network_config(test_config)
            .build();

        let mut network = TestNetwork::new(config, TEST_UPGRADE).await;
        let client: Client<ClientErr, StaticVersion<0, 1>> = Client::new(url);
        client.connect(None).await;

        // Get a leaf stream so that we can wait for various events. Also keep track of each leaf
        // yielded, which we can use as ground truth later in the test.
        let mut actual_leaves = vec![];
        let mut actual_blocks = vec![];
        let mut leaves = client
            .socket("availability/stream/leaves/0")
            .subscribe::<LeafQueryData<SeqTypes>>()
            .await
            .unwrap()
            .zip(
                client
                    .socket("availability/stream/blocks/0")
                    .subscribe::<BlockQueryData<SeqTypes>>()
                    .await
                    .unwrap(),
            )
            .map(|(leaf, block)| {
                let leaf = leaf.unwrap();
                let block = block.unwrap();
                actual_leaves.push(leaf.clone());
                actual_blocks.push(block);
                leaf
            });

        let first_epoch = {
            let leaf: LeafQueryData<SeqTypes> = leaves.next().await.unwrap();
            leaf.leaf().epoch(EPOCH_HEIGHT).unwrap()
        };

        // Wait for two epoch changes (so we get to the first epoch that actually uses the stake
        // table).
        let mut epoch_heights = [0; 2];
        for (i, epoch_height) in epoch_heights.iter_mut().enumerate() {
            let desired_epoch = first_epoch + (i as u64) + 1;
            *epoch_height = loop {
                let leaf = leaves.next().await.unwrap();
                let epoch = leaf.leaf().epoch(EPOCH_HEIGHT).unwrap();
                if epoch > desired_epoch {
                    tracing::info!(
                        height = leaf.height(),
                        ?desired_epoch,
                        ?epoch,
                        "changed epoch"
                    );
                    break leaf.height();
                }
                tracing::info!(
                    ?desired_epoch,
                    height = leaf.header().height(),
                    view = ?leaf.leaf().view_number(),
                    "waiting for epoch change"
                );
            };
        }

        // Wait a few more blocks.
        let max_block = epoch_heights[1] + 1;
        loop {
            let leaf = leaves.next().await.unwrap();
            if leaf.height() > max_block {
                break;
            }
            tracing::info!(max_block, height = leaf.height(), "waiting for block");
        }

        // Stop consensus. All the blocks we are going to query have already been produced.
        // Continuing to run consensus would just waste resources while we check stuff.
        network.stop_consensus().await;

        // Check light client. Querying every single block is too slow, so we'll check a few blocks
        // around various critical points:
        let heights =
        // * The first few blocks, including genesis
            (0..=1)
        // * A few blocks just before and after the first epoch change
            .chain(epoch_heights[0]-1..=epoch_heights[0] + 1)
        // * A few blocks just before and after the stake table comes into effect
            .chain(epoch_heights[1]-1..=max_block);

        check_light_client_proofs(
            &client,
            &actual_leaves,
            &actual_blocks,
            heights,
            EPOCH_HEIGHT,
        )
        .await;
        check_light_client_stake_table(&client, &*network.server.persistence(), first_epoch).await;
    }

    /// Light clients still prove mainnet's leaves from before its 0.3 upgrade, across it and across
    /// the first epoch on the stake table, all produced by legacy consensus.
    #[apply(sql_data_sources)]
    async fn test_legacy_light_client_completeness<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        let chain = LegacyChain::load("v2-v3")?;
        let replay = chain.replay::<D>().await?;
        let epoch_height = chain.epoch_height();
        let leaves: Vec<_> = chain.blocks.iter().map(|b| b.leaf.clone()).collect();
        let blocks: Vec<_> = chain.blocks.iter().map(|b| b.block.clone()).collect();

        let upgraded = leaves
            .iter()
            .find(|leaf| leaf.header().version() >= EPOCH_VERSION)
            .context("the chain upgrades to 0.3")?;
        let upgrade_height = upgraded.height();
        let first_epoch = upgraded.leaf().epoch(epoch_height).unwrap();
        let epoch_change = |epoch: EpochNumber| {
            leaves
                .iter()
                .find(|leaf| leaf.leaf().epoch(epoch_height).is_some_and(|e| e > epoch))
                .map(|leaf| leaf.height())
                .context("the chain changes epoch")
        };
        let epoch_heights = [
            epoch_change(first_epoch + 1)?,
            epoch_change(first_epoch + 2)?,
        ];
        let max_block = epoch_heights[1] + 1;
        ensure!(
            max_block < chain.tip(),
            "a header proof needs the block after it"
        );

        let heights = (0..=1)
            .chain(upgrade_height - 1..=upgrade_height + 1)
            .chain(epoch_heights[0] - 1..=epoch_heights[0] + 1)
            .chain(epoch_heights[1] - 1..=max_block);
        check_light_client_proofs(&replay.client, &leaves, &blocks, heights, epoch_height).await;
        check_light_client_stake_table(&replay.client, &replay.persistence().await?, first_epoch)
            .await;
        Ok(())
    }

    /// Test that `fetch_leaf` returns a leaf with exactly the requested block height.
    #[apply(sql_data_sources)]
    async fn test_fetch_leaf_returns_exact_height<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) -> anyhow::Result<()> {
        const EPOCH_HEIGHT: u64 = 10;
        const NUM_NODES: usize = 5;
        const TARGET_HEIGHT: u64 = EPOCH_HEIGHT * 3 + 2;

        let network_config = TestConfigBuilder::default()
            .epoch_height(EPOCH_HEIGHT)
            .build();

        let port = reserve_tcp_port().expect("No ports free for query service");

        let (storage, persistence) = node_storage::<D, NUM_NODES>().await;

        let catchup_peers = std::array::from_fn(|_| {
            StatePeers::<StaticVersion<0, 1>>::from_urls(
                vec![format!("http://localhost:{port}").parse().unwrap()],
                Default::default(),
                Duration::from_secs(2),
                &NoMetrics,
            )
        });

        let config = TestNetworkConfigBuilder::with_num_nodes()
            .api_config(D::options(&storage[0], Options::with_port(port)))
            .network_config(network_config)
            .persistences(persistence)
            .catchups(catchup_peers)
            .build();

        let network = TestNetwork::new(config, TEST_UPGRADE).await;

        // Wait for chain to advance past our target height
        let height_client: Client<ClientErr, StaticVersion<0, 1>> =
            Client::new(format!("http://localhost:{port}").parse().unwrap());
        wait_until_block_height(&height_client, "node/block-height", TARGET_HEIGHT + 5).await;

        let coordinator = network.server.node_state().coordinator;

        // Use StatePeers to fetch the leaf at the exact target height
        let catchup = StatePeers::<StaticVersion<0, 1>>::from_urls(
            vec![format!("http://localhost:{port}").parse().unwrap()],
            Default::default(),
            Duration::from_secs(5),
            &NoMetrics,
        );

        let leaf = catchup.fetch_leaf(coordinator, TARGET_HEIGHT).await?;

        assert_eq!(
            leaf.height(),
            TARGET_HEIGHT,
            "fetch_leaf must return the leaf at exactly the requested height"
        );

        Ok(())
    }

    /// Start a network at V5 from genesis, restart ALL nodes just before an epoch transition block
    /// (`boundary - 3`), and confirm the chain keeps producing blocks afterward.
    #[apply(sql_data_sources)]
    async fn test_v5_restart_before_epoch_boundary<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        const NUM_NODES: usize = 3;
        const EPOCH_HEIGHT: u64 = 10;
        // Rewards start in epoch 4. Restart 3 blocks before the boundary that closes epoch 4, so
        // the restarted network produces the boundary block (`4 * EPOCH_HEIGHT`) itself.
        const RESTART_EPOCH: u64 = 4;
        const RESTART_BOUNDARY: u64 = RESTART_EPOCH * EPOCH_HEIGHT;
        const RESTART_HEIGHT: u64 = RESTART_BOUNDARY - 3;
        // Blocks to produce after the restart before declaring success.
        const BLOCKS_AFTER_RESTART: u64 = 5;

        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");

        // Slow empty-block production so we comfortably stop at the exact target height. On an idle
        // chain the empty-block time is ~`builder_timeout`; raise `next_view_timeout` above it so
        // the slow (but healthy) views aren't treated as failures.
        let network_config = TestConfigBuilder::<NUM_NODES>::default()
            .epoch_height(EPOCH_HEIGHT)
            .builder_timeout(Duration::from_secs(3))
            .next_view_timeout(Duration::from_secs(10))
            .build();

        let (storage, persistence) = node_storage::<D, NUM_NODES>().await;

        let config = TestNetworkConfigBuilder::<NUM_NODES, _, _>::with_num_nodes()
            .api_config(D::options(&storage[0], Options::with_port(port)))
            .persistences(persistence.clone())
            .network_config(network_config)
            .build();

        let mut network = TestNetwork::new(config, TEST_UPGRADE).await;

        // Watch the decide stream and stop as soon as `boundary - 3` is decided. Consuming the
        // stream (rather than polling `decided_leaf`) makes this independent of block timing: we
        // see every decided leaf and stop the network the moment the target height appears, so we
        // can never race past it regardless of how fast blocks are produced.
        {
            let mut events = network.server.event_stream();
            'wait: loop {
                let event = events
                    .next()
                    .await
                    .expect("event stream ended unexpectedly");
                let CoordinatorEvent::NewDecide {
                    leaf_infos: leaf_chain,
                    ..
                } = event
                else {
                    continue;
                };
                // `leaf_chain` is newest-first; once any decided leaf has reached the target
                // height, the chain is at or past it.
                for LeafInfo { leaf, .. } in leaf_chain.iter() {
                    if leaf.block_header().height() >= RESTART_HEIGHT {
                        break 'wait;
                    }
                }
            }
        }

        let restart_height = network.server.decided_leaf().await.height();
        tracing::info!(
            restart_height,
            restart_epoch = RESTART_EPOCH,
            restart_boundary = RESTART_BOUNDARY,
            "restarting all nodes 3 blocks before an epoch boundary"
        );

        // Clone the TestConfig before dropping the network so the anvil/L1/contracts stay alive.
        let saved_cfg = network.cfg.clone();
        // The genesis states carry the deployed stake table, so the rebuild deploys no new one.
        let genesis_states: [_; NUM_NODES] = std::array::from_fn(|i| network.genesis_state(i));

        network.stop_consensus().await;
        drop(network);

        // Rebuild reusing the same persistence so nodes resume from stored state.
        let port2 = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let config2 = TestNetworkConfigBuilder::<NUM_NODES, _, _>::with_num_nodes()
            .api_config(D::options(&storage[0], Options::with_port(port2)))
            .persistences(persistence)
            .network_config(saved_cfg)
            .states(genesis_states)
            .build();
        let network2 = TestNetwork::new(config2, TEST_UPGRADE).await;

        // The restarted network must keep advancing, including across the next epoch boundary.
        // Require BLOCKS_AFTER_RESTART new decides, using a lack-of-progress watchdog so a
        // healthy-but-slow chain still passes.
        let target_height = restart_height + BLOCKS_AFTER_RESTART;
        let stall_limit = 30; // 30 polls * 2s = 60s without a new decide => stalled
        let mut last_height = network2.server.decided_leaf().await.height();
        let mut stalled_polls = 0;
        while last_height < target_height {
            sleep(Duration::from_secs(2)).await;
            let height = network2.server.decided_leaf().await.height();
            if height > last_height {
                last_height = height;
                stalled_polls = 0;
            } else {
                stalled_polls += 1;
                if stalled_polls >= stall_limit {
                    panic!(
                        "chain stalled after restart 3 blocks before boundary {RESTART_BOUNDARY}: \
                         no new decide for 60s at height {last_height}, unable to produce/cross \
                         the epoch boundary (target height was {target_height})."
                    );
                }
            }
        }
    }

    /// The L1 light client lags behind the stored tree, with its finalized height inside an epoch
    /// (the decaf incident of 2026-11-17). Claims at that height read the tree at the epoch
    /// boundary below it, so GC must keep that tree.
    #[rstest]
    #[case::decaf_incident(23_715_000, 23_699_812, 3000, 23_697_000)]
    #[case::finalized_one_past_boundary(23_715_000, 23_697_001, 3000, 23_697_000)]
    #[case::finalized_one_below_boundary(23_715_000, 23_699_999, 3000, 23_697_000)]
    #[case::finalized_past_first_boundary(200, 11, 10, 10)]
    #[case::water_devnet_lag(1_554_000, 1_537_500, 3000, 1_536_000)]
    #[case::mainnet_lag_five_epochs(31_920_000, 31_700_000, 40_000, 31_680_000)]
    #[case::mainnet_lag_many_epochs(32_400_000, 31_700_000, 40_000, 31_680_000)]
    fn reward_tree_gc_height_keeps_claim_boundary_of_lagging_light_client(
        #[case] height: u64,
        #[case] finalized: u64,
        #[case] epoch_height: u64,
        #[case] expected: u64,
        #[values(EPOCH_REWARD_VERSION, NEW_PROTOCOL_VERSION, MAX_SUPPORTED_VERSION)]
        version: Version,
    ) {
        assert_eq!(
            reward_tree_gc_height(height, finalized, epoch_height, version),
            expected,
            "tree stored at {height}, L1-finalized height {finalized}, epoch height \
             {epoch_height}, version {version}: claims read the tree at {expected}"
        );
    }

    /// Reward trees only at epoch boundaries, in cases without the claim bug: GC keeps the five
    /// newest boundary trees and the boundary tree claims read, and deletes all trees below both.
    #[rstest]
    #[case::decaf_one_epoch_earlier(23_712_000, 23_699_812, 3000, 23_697_000)]
    #[case::light_client_current(23_715_000, 23_714_000, 3000, 23_700_000)]
    #[case::light_client_at_tip(23_715_000, 23_715_000, 3000, 23_700_000)]
    #[case::finalized_at_boundary_large_lag(23_715_000, 23_697_000, 3000, 23_697_000)]
    #[case::finalized_at_first_boundary(23_715_000, 3000, 3000, 3000)]
    #[case::state_loop_behind_light_client(23_715_000, 23_800_000, 3000, 23_700_000)]
    #[case::mainnet_light_client_current(31_920_000, 31_910_000, 40_000, 31_720_000)]
    #[case::first_epoch_past_retention(18_000, 17_000, 3000, 3000)]
    #[case::early_chain_fifth_epoch(15_000, 14_500, 3000, 0)]
    #[case::early_chain_second_epoch(4_000, 3_500, 3000, 0)]
    #[case::genesis(0, 0, 3000, 0)]
    #[case::finalized_zero(23_715_000, 0, 3000, 0)]
    // No claims in the first epoch: GC keeps everything from the finalized height up.
    #[case::finalized_in_first_epoch(23_715_000, 2_999, 3000, 2_999)]
    #[case::epoch_height_one_lag(100, 50, 1, 50)]
    #[case::epoch_height_one_current(100, 99, 1, 95)]
    fn reward_tree_gc_height_epoch_reward_trees(
        #[case] height: u64,
        #[case] finalized: u64,
        #[case] epoch_height: u64,
        #[case] expected: u64,
        #[values(EPOCH_REWARD_VERSION, NEW_PROTOCOL_VERSION, MAX_SUPPORTED_VERSION)]
        version: Version,
    ) {
        assert_eq!(
            reward_tree_gc_height(height, finalized, epoch_height, version),
            expected,
            "tree stored at {height}, L1-finalized height {finalized}, epoch height \
             {epoch_height}, version {version}"
        );
    }

    /// A reward tree at every block (V4), where claims read the tree at the finalized height
    /// itself: GC keeps the current epoch and the finalized height. The epoch boundary rule must
    /// not apply, as it would keep up to a whole epoch of extra trees.
    #[rstest]
    #[case::large_lag(23_715_000, 23_699_812, 3000, 23_699_812)]
    #[case::light_client_current(23_715_000, 23_714_000, 3000, 23_712_000)]
    #[case::height_inside_epoch(23_713_000, 23_712_500, 3000, 23_712_000)]
    #[case::mainnet_lag(31_920_000, 31_700_000, 40_000, 31_700_000)]
    #[case::first_epoch(2_000, 1_500, 3000, 0)]
    #[case::finalized_zero(23_715_000, 0, 3000, 0)]
    fn reward_tree_gc_height_per_block_reward_trees(
        #[case] height: u64,
        #[case] finalized: u64,
        #[case] epoch_height: u64,
        #[case] expected: u64,
    ) {
        assert_eq!(
            reward_tree_gc_height(
                height,
                finalized,
                epoch_height,
                DRB_AND_HEADER_UPGRADE_VERSION
            ),
            expected,
            "tree stored at {height}, L1-finalized height {finalized}, epoch height {epoch_height}"
        );
    }

    /// Every stored height and every L1-finalized height up to it, over 20 epochs.
    #[rstest]
    #[case::epoch_reward(EPOCH_REWARD_VERSION)]
    #[case::new_protocol(NEW_PROTOCOL_VERSION)]
    #[case::max_supported(MAX_SUPPORTED_VERSION)]
    fn reward_tree_gc_height_sweep_epoch_reward_trees(#[case] version: Version) {
        let epoch_height = 10;
        for height in 0..=200 {
            let five_newest_boundaries =
                epoch_from_block_number(height, epoch_height).saturating_sub(5) * epoch_height;
            for finalized in 0..=height {
                let gc_height = reward_tree_gc_height(height, finalized, epoch_height, version);
                // The tree the claims path reads.
                let claim_boundary = reward_proof_boundary(finalized, epoch_height);
                let context = format!(
                    "tree stored at {height}, L1-finalized height {finalized}, epoch height \
                     {epoch_height}, version {version}"
                );
                if let Some(boundary) = claim_boundary {
                    assert!(
                        gc_height <= boundary,
                        "{context}: GC height {gc_height} deletes the tree at {boundary} that \
                         claims read"
                    );
                }
                assert!(
                    gc_height <= five_newest_boundaries,
                    "{context}: GC height {gc_height} deletes one of the five newest boundary \
                     trees, which start at {five_newest_boundaries}"
                );
                assert_eq!(
                    gc_height,
                    five_newest_boundaries.min(claim_boundary.unwrap_or(finalized)),
                    "{context}: GC keeps more than it must"
                );
            }
        }
    }

    /// Every stored height and every L1-finalized height up to it, over 20 epochs.
    #[test]
    fn reward_tree_gc_height_sweep_per_block_reward_trees() {
        let epoch_height = 10;
        for height in 0..=200 {
            let current_epoch_start =
                epoch_from_block_number(height, epoch_height).saturating_sub(1) * epoch_height;
            for finalized in 0..=height {
                assert_eq!(
                    reward_tree_gc_height(
                        height,
                        finalized,
                        epoch_height,
                        DRB_AND_HEADER_UPGRADE_VERSION
                    ),
                    current_epoch_start.min(finalized),
                    "tree stored at {height}, L1-finalized height {finalized}, epoch height \
                     {epoch_height}"
                );
            }
        }
    }
}
