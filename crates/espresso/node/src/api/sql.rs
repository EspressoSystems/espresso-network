use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, anyhow, bail, ensure};
use async_trait::async_trait;
use committable::{Commitment, Committable};
use espresso_types::{
    BlockMerkleCommitment, BlockMerkleTree, ChainConfig, FeeAccount, FeeMerkleCommitment,
    FeeMerkleTree, Leaf2, NodeState, ValidatedState, get_l1_deposits,
    v0::traits::PersistenceOptions as _,
    v0_1::IterableFeeInfo,
    v0_3::{
        REWARD_MERKLE_TREE_V1_HEIGHT, RewardAccountProofV1, RewardAccountQueryDataV1,
        RewardAccountV1, RewardMerkleTreeV1,
    },
    v0_4::{PermittedRewardMerkleTreeV2, RewardAccountV2, RewardMerkleTreeV2},
    v0_6::RewardAccountQueryDataV2,
};
use futures::future::Future;
use hotshot_metrics::Metrics;
use hotshot_new_protocol::network::MIN_MESSAGE_LIMIT;
use hotshot_query_service::{
    QueryError, QueryResult, Resolvable,
    availability::{AvailabilityDataSource, LeafId, LeafQueryData},
    data_source::{
        VersionedDataSource,
        storage::{
            AvailabilityStorage, MerklizedStateStorage, NodeStorage,
            pruning::{PrunedHeightStorage as _, PrunerCfg, PrunerConfig},
        },
    },
    fetching::{self, request::Certificate2Request},
    merklized_state::Snapshot,
    status::HasMetrics as _,
};
use hotshot_types::{
    data::{EpochNumber, QuorumProposalWrapper, ViewNumber},
    message::Proposal,
    traits::{ValidatedState as _, election::MembershipSnapshot},
    utils::{epoch_from_block_number, is_last_block},
    vote::HasViewNumber,
};
use jf_merkle_tree_compat::{
    ForgetableMerkleTreeScheme, ForgetableUniversalMerkleTreeScheme, LookupResult,
    MerkleTreeScheme, prelude::MerkleNode,
};
use light_client::storage::LightClientDbOptions;
use process_metrics::ProcessMetrics;
use sqlx::{Encode, Row, Type};
use tokio::time::sleep;
use vbs::version::Version;
use versions::{
    DRB_AND_HEADER_UPGRADE_VERSION, EPOCH_REWARD_VERSION, EPOCH_VERSION, NEW_PROTOCOL_VERSION,
};

use super::{
    persistence::{BackendOptions as _, Options},
    qs::{
        Backend as _, Config, Db, DbKind, SqlDataSource, SqlStorage, StripCfg, Transaction,
        TransactionMode, UnprovenEpoch, UnprovenReason, Write, query_as,
    },
};
use crate::{
    SeqTypes,
    api::{
        ApiState, BlocksFrontier, LightClientProvider, RewardMerkleTreeDataSource,
        RewardMerkleTreeV2Data,
        data_source::{DataSourceOptions, NodeStateDataSource as _, Provider, SequencerDataSource},
        options::{self, Query, get_public_env_vars, init_query_data_source},
        state::{NodeApiStateImpl, stripped_cert2},
        update::{ApiEventConsumer, ApiSink},
    },
    catchup::{CatchupStorage, NullStateCatchup},
    context::TaskList,
    persistence::{ChainConfigPersistence, sql::Options as SqlOptions},
    request_response::data_source::Storage as RequestResponseStorage,
    state::{
        EmptyStateStart, compute_state_update, reward_proof_boundary, update_state_storage_loop,
    },
    util::BoundedJoinSet,
};

pub type DataSource = SqlDataSource<SeqTypes, Provider>;

impl DataSourceOptions for Options {
    type DataSource = DataSource;

    fn enable_query_module(&self, opt: options::Options, query: Query) -> options::Options {
        opt.query_sql(query, self.clone().into_inner())
    }

    fn light_client_db(&self, query: &Query) -> anyhow::Result<LightClientDbOptions> {
        Ok(Db::light_client_db(&Config::try_from(&**self)?, query))
    }
}

#[async_trait]
impl SequencerDataSource for DataSource {
    type Options = Options;

    async fn create(opt: Self::Options, provider: Provider, reset: bool) -> anyhow::Result<Self> {
        let fetch_limit = opt.fetch_rate_limit;
        let active_fetch_delay = opt.active_fetch_delay;
        let chunk_fetch_delay = opt.chunk_fetch_delay;
        let mut cfg = Config::try_from(&*opt)?;

        if reset {
            cfg = cfg.reset_schema();
        }

        let mut builder = cfg.builder(provider).await?;

        if let Some(limit) = fetch_limit {
            builder = builder.with_rate_limit(limit);
        }

        if opt.lightweight {
            tracing::warn!("enabling light weight mode..");
            builder = builder.leaf_only();
        }

        // Transaction and payload totals count from genesis, and a pruned node never has those
        // blocks. Without an aggregator, the data source also deletes the totals an earlier run
        // left.
        if opt.prune {
            builder = builder.disable_aggregator();
        }

        if let Some(delay) = active_fetch_delay {
            builder = builder.with_active_fetch_delay(delay);
        }
        if let Some(delay) = chunk_fetch_delay {
            builder = builder.with_chunk_fetch_delay(delay);
        }
        if let Some(chunk_size) = opt.sync_status_chunk_size {
            builder = builder.with_sync_status_chunk_size(chunk_size);
        }
        if let Some(ttl) = opt.sync_status_ttl {
            builder = builder.with_sync_status_ttl(ttl);
        }
        if let Some(chunk_size) = opt.proactive_scan_chunk_size {
            builder = builder.with_proactive_range_chunk_size(chunk_size);
        }
        if let Some(timeout) = opt.proactive_fetch_timeout {
            builder = builder.with_proactive_fetch_timeout(timeout);
        }
        if let Some(interval) = opt.proactive_scan_interval {
            builder = builder.with_proactive_interval(interval);
        }
        if opt.disable_proactive_fetching {
            builder = builder.disable_proactive_fetching();
        }

        builder.build().await
    }
}

/// Start the query module of `api` over this backend, returning what consensus needs from it.
pub(in crate::api) async fn init_query_module(
    api: &options::Options,
    query_opt: Query,
    mod_opt: Options,
    state: ApiState,
    tasks: &mut TaskList,
) -> anyhow::Result<(
    Box<dyn Metrics>,
    Box<dyn ApiSink>,
    Option<RequestResponseStorage>,
)> {
    let mut provider = Provider::default();

    // Use the database itself as a fetching provider: sometimes we can fetch data that is
    // missing from the query service from ephemeral consensus storage.
    let db_provider = mod_opt.clone().create().await?;
    provider = provider
        .with_block_provider(db_provider.clone())
        .with_vid_common_provider(db_provider);
    // If that fails, fetch missing data from peers.
    let light_client_db = mod_opt.light_client_db(&query_opt)?;
    let small_object_range_limit = query_opt.small_object_range_limit;
    let light_client = Arc::new(LightClientProvider::new(
        query_opt.peers,
        state.clone(),
        query_opt.light_client,
        light_client_db,
    )?);
    provider = provider.with_provider(Arc::clone(&light_client));

    let ranges_concurrency = mod_opt.ranges_concurrency;
    let ds = DataSource::create(mod_opt.clone(), provider, false).await?;
    let inner_storage = ds.inner();
    tasks.spawn("process_metrics", ProcessMetrics::new(ds.metrics()).run());
    if let Some(stripper) = SignatureStripper::new(&mod_opt) {
        let epoch_height = {
            let state = state.clone();
            async move { state.node_state().await.epoch_height }
        };
        tasks.spawn(
            "signature stripping",
            stripper.run(ds.clone(), Arc::clone(&light_client), epoch_height),
        );
    }
    let (registry, ds) = init_query_data_source(ds, state.clone());
    light_client.set_metrics(registry.clone());

    let get_node_state = {
        let state = state.clone();
        async move { state.node_state().await }
    };
    let empty_state_start = if mod_opt.prune {
        EmptyStateStart::RecentBoundary
    } else {
        EmptyStateStart::Genesis
    };
    tasks.spawn(
        "merklized state storage update loop",
        update_state_storage_loop(ds.clone(), get_node_state, light_client, empty_state_start),
    );

    // Archive mode disables the pruner, so nothing else bounds the merklized state tables.
    if mod_opt.archive && !mod_opt.archive_full_state {
        let get_node_state = {
            let state = state.clone();
            async move { state.node_state().await }
        };
        tasks.spawn(
            "archive state garbage collector",
            ArchiveStateGc::new(&mod_opt).run(inner_storage.clone(), get_node_state),
        );
    }

    let port = api.http.port;
    let env_vars = get_public_env_vars().unwrap_or_default();
    let node_cfg = api.public_node_config.as_deref().cloned();
    let modules = espresso_api::OptionalModules {
        submit: api.submit.is_some(),
        config: api.config.is_some(),
        explorer: api.explorer.is_some(),
        ..Default::default()
    };
    let max_connections = api.http.max_connections;
    // Both transports serve the same state; cloning shares the env vars and node config
    // rather than copying the genesis they embed.
    let mut api_state = NodeApiStateImpl::new(ds.clone())
        .with_env_vars(env_vars)
        .with_public_node_config(node_cfg);
    if let Some(ranges_concurrency) = ranges_concurrency {
        api_state = api_state.with_ranges_concurrency(ranges_concurrency);
    }
    if let Some(limit) = small_object_range_limit {
        api_state = api_state.with_small_object_range_limit(limit);
    }
    let tonic_state = api_state.clone();
    tasks.spawn("API server", async move {
        if let Err(e) = espresso_api::serve_axum(port, api_state, modules, max_connections).await {
            tracing::error!("Axum server error: {}", e);
        }
        anyhow::Ok(())
    });

    if let Some(tonic_port) = api.http.tonic_port {
        tasks.spawn("Tonic gRPC server", async move {
            if let Err(e) = espresso_api::serve_tonic(tonic_port, tonic_state, modules).await {
                tracing::error!("Tonic gRPC server error: {}", e);
            }
        });
    }

    Ok((
        registry,
        Box::new(ApiEventConsumer::from(ds)),
        Some(RequestResponseStorage::Sql(inner_storage)),
    ))
}

/// Prune archive state older than the light client contract's retained history. Block merkle paths
/// below the marker are rebuilt on request from newer snapshots; fee and reward state is gone.
///
/// TODO: the `hash` rows these deletes orphan are never collected.
#[derive(Clone, Debug)]
pub(crate) struct ArchiveStateGc {
    /// Heights retained regardless of the light client.
    min_retention: u64,
    cfg: PrunerCfg,
}

impl ArchiveStateGc {
    pub(crate) fn new(opt: &SqlOptions) -> Self {
        Self {
            min_retention: opt.archive_state_min_retention,
            cfg: PrunerCfg::from(opt.pruning),
        }
    }

    pub(crate) async fn run(
        self,
        storage: Arc<SqlStorage>,
        instance: impl Future<Output = NodeState>,
    ) {
        let node_state = instance.await;
        loop {
            sleep(self.cfg.interval()).await;
            if let Err(err) = self.collect(&storage, &node_state).await {
                tracing::warn!(
                    err = %format!("{err:#}"),
                    "archive state garbage collection failed"
                );
            }
        }
    }

    async fn collect(&self, storage: &SqlStorage, node_state: &NodeState) -> anyhow::Result<()> {
        let Some(history_start) = node_state
            .light_client_history_start()
            .await
            .context("reading the oldest light client root")?
        else {
            tracing::info!("light client reports no retained history; retaining all state");
            return Ok(());
        };
        storage
            .prune_state_below(history_start, self.min_retention, &self.cfg)
            .await
    }
}

/// The pause between two runs of the [`SignatureStripper`]. One with nothing to delete only makes
/// a few lookups by key.
const STRIP_INTERVAL: Duration = Duration::from_secs(300);

/// How long the [`SignatureStripper`] waits for a leaf from peers before it pauses.
const LEAF_FETCH_TIMEOUT: Duration = Duration::from_secs(60);

/// Deletes the signatures of old SLH-DSA certificates from the query database, see
/// [`SqlStorage::strip_signatures`].
#[derive(Clone, Copy, Debug)]
pub struct SignatureStripper {
    retained_epochs: u64,
}

impl SignatureStripper {
    /// `None` unless `opt` turns stripping on.
    pub fn new(opt: &SqlOptions) -> Option<Self> {
        opt.strip_signatures.then_some(Self {
            retained_epochs: opt.strip_signatures_retained_epochs,
        })
    }

    /// Strips each epoch of `ds` once it is old enough, for as long as the node runs.
    ///
    /// It asks `peers` for a cert2 that ends an epoch and is missing. The data source itself would
    /// not do in every case: a lightweight one fetches no cert2s, and others do not fetch one that
    /// is stored without its signatures.
    pub async fn run<P>(
        self,
        ds: DataSource,
        peers: P,
        epoch_height: impl Future<Output = Option<u64>>,
    ) where
        P: fetching::Provider<SeqTypes, Certificate2Request>,
    {
        let Some(epoch_height) = epoch_height.await else {
            tracing::warn!("signatures are not deleted, as this network has no epochs");
            return;
        };
        let cfg = StripCfg {
            epoch_height,
            retained_epochs: self.retained_epochs,
        };
        let storage = ds.inner();
        let mut last_fetched = None;
        loop {
            match storage.strip_signatures::<SeqTypes>(&cfg).await {
                Ok(None) => {},
                Ok(Some(epoch)) => {
                    match Self::fetch_missing(&ds, &peers, &cfg, &epoch).await {
                        // Go on at once, unless what was fetched for this did not help before.
                        Ok(()) if last_fetched.as_ref() != Some(&epoch) => {
                            last_fetched = Some(epoch);
                            continue;
                        },
                        Ok(()) => {},
                        Err(err) => {
                            let height = epoch.height;
                            tracing::warn!(height, "the epoch still keeps its signatures: {err:#}")
                        },
                    }
                },
                Err(err) => tracing::warn!("deleting old signatures failed: {err:#}"),
            }
            sleep(STRIP_INTERVAL).await;
        }
    }

    /// Logs why `epoch` keeps its signatures, and asks peers for what is missing or wrong.
    async fn fetch_missing<P>(
        ds: &DataSource,
        peers: &P,
        cfg: &StripCfg,
        epoch: &UnprovenEpoch,
    ) -> anyhow::Result<()>
    where
        P: fetching::Provider<SeqTypes, Certificate2Request>,
    {
        let height = epoch.height;
        match &epoch.reason {
            UnprovenReason::MissingLeaf => {
                tracing::warn!(
                    height,
                    "the leaf of the last block of an epoch is missing, so no signatures are \
                     deleted from that epoch on; asking peers for it"
                );
                let leaf = AvailabilityDataSource::get_leaf(ds, height as usize).await;
                leaf.with_timeout(LEAF_FETCH_TIMEOUT)
                    .await
                    .context("no peer sent the leaf")?;
                Ok(())
            },
            UnprovenReason::MissingCert2 => {
                tracing::warn!(
                    height,
                    "the cert2 of the last block of an epoch is missing, so no signatures are \
                     deleted from that epoch on; asking peers for it"
                );
                Self::fetch_cert2(&ds.inner(), peers, cfg, height).await
            },
            UnprovenReason::MismatchedCert2(mismatch) => {
                tracing::error!(
                    height,
                    mismatch,
                    "the cert2 of the last block of an epoch does not match the stored leaf, so \
                     no signatures are deleted from that epoch on; the stored data is corrupted \
                     or forged; asking peers for a cert2 that matches"
                );
                Self::fetch_cert2(&ds.inner(), peers, cfg, height).await
            },
        }
    }

    /// Stores the cert2 that peers have for `height`, if it certifies the stored leaf.
    async fn fetch_cert2<P>(
        storage: &SqlStorage,
        peers: &P,
        cfg: &StripCfg,
        height: u64,
    ) -> anyhow::Result<()>
    where
        P: fetching::Provider<SeqTypes, Certificate2Request>,
    {
        let cert2 = peers
            .fetch(Certificate2Request { height })
            .await
            .flatten()
            .context("no peer sent it")?;
        storage.store_epoch_end_cert2(cfg, height, cert2).await
    }
}

impl RewardMerkleTreeDataSource for SqlStorage {
    async fn load_v1_reward_account_proof(
        &self,
        height: u64,
        account: RewardAccountV1,
    ) -> anyhow::Result<RewardAccountQueryDataV1> {
        let mut tx = self.read().await.context(format!(
            "opening transaction to fetch v1 reward account {account:?}; height {height}"
        ))?;

        let block_height = NodeStorage::<SeqTypes>::block_height(&mut tx)
            .await
            .context("getting block height")? as u64;
        ensure!(
            block_height > 0,
            "cannot get accounts for height {height}: no blocks available"
        );

        // Check if we have the desired state snapshot. If so, we can load the desired accounts
        // directly.
        if height < block_height {
            let (tree, _) = load_v1_reward_accounts(self, height, &[account])
                .await
                .with_context(|| {
                    format!("failed to load v1 reward account {account:?} at height {height}")
                })?;

            let (proof, balance) = RewardAccountProofV1::prove(&tree, account.into())
                .with_context(|| {
                    format!("reward account {account:?} not available at height {height}")
                })?;

            Ok(RewardAccountQueryDataV1 { balance, proof })
        } else {
            bail!(
                "requested height {height} is not yet available (latest block height: \
                 {block_height})"
            );
        }
    }

    fn persist_tree(
        &self,
        height: u64,
        merkle_tree: Vec<u8>,
    ) -> impl Send + Future<Output = anyhow::Result<()>> {
        async move {
            let mut tx = self
                .write()
                .await
                .context("opening transaction for reward merkle tree v2")?;

            tx.upsert(
                "reward_merkle_tree_v2_data",
                ["height", "balances"],
                ["height"],
                [(height as i64, merkle_tree)],
            )
            .await?;

            hotshot_query_service::data_source::Transaction::commit(tx)
                .await
                .context("Transaction to store reward merkle tree v2 failed.")
        }
    }

    fn load_tree(&self, height: u64) -> impl Send + Future<Output = anyhow::Result<Vec<u8>>> {
        async move {
            let mut tx = self
                .read()
                .await
                .context("opening transaction for state update")?;

            let row = sqlx::query(
                r#"
                SELECT balances
                FROM reward_merkle_tree_v2_data
                WHERE height = $1
                "#,
            )
            .bind(height as i64)
            .fetch_optional(tx.as_mut())
            .await?
            .context(format!(
                "No reward merkle tree for height {} in storage",
                height
            ))?;

            row.try_get::<Vec<u8>, _>("balances")
                .context("Missing field balances from row; this should never happen")
        }
    }

    fn load_latest_tree(
        &self,
        height: u64,
    ) -> impl Send + Future<Output = anyhow::Result<Vec<u8>>> {
        async move {
            let mut tx = self
                .read()
                .await
                .context("opening transaction for load_latest_tree")?;

            let row = sqlx::query(
                r#"
                SELECT balances
                FROM reward_merkle_tree_v2_data
                WHERE height <= $1
                ORDER BY height DESC
                LIMIT 1
                "#,
            )
            .bind(height as i64)
            .fetch_optional(tx.as_mut())
            .await?
            .context(format!(
                "No reward merkle tree at or below height {} in storage",
                height
            ))?;

            row.try_get::<Vec<u8>, _>("balances")
                .context("Missing field balances from row; this should never happen")
        }
    }

    fn persist_proofs(
        &self,
        height: u64,
        proofs: impl Iterator<Item = (Vec<u8>, Vec<u8>)> + Send,
    ) -> impl Send + Future<Output = anyhow::Result<()>> {
        async move {
            let mut iter = proofs.map(|(account, proof)| (height as i64, account, proof));

            loop {
                let mut chunk = Vec::with_capacity(20);

                for _ in 0..20 {
                    let Some(row) = iter.next() else {
                        continue;
                    };
                    chunk.push(row);
                }

                if chunk.is_empty() {
                    break;
                }

                let mut tx = self
                    .write()
                    .await
                    .context("opening transaction for state update")?;

                tokio::spawn(async move {
                    tx.upsert(
                        "reward_merkle_tree_v2_proofs",
                        ["height", "account", "proof"],
                        ["height", "account"],
                        chunk,
                    )
                    .await?;

                    hotshot_query_service::data_source::Transaction::commit(tx)
                        .await
                        .context("Transaction to store reward merkle tree failed.")?;

                    Ok::<_, anyhow::Error>(())
                });
            }
            Ok(())
        }
    }

    /// Load a reward proof for a given height and account.
    ///
    /// For V5+ (epoch rewards), if the requested height is not an epoch boundary,
    /// resolves to the previous epoch's last block. Verifies the boundary block is
    /// V5+ to handle V4→V5 upgrades.
    /// For V4 (per-block rewards), proofs are stored at every block height.
    fn load_proof(
        &self,
        height: u64,
        account: Vec<u8>,
        epoch_height: u64,
    ) -> impl Send + Future<Output = anyhow::Result<Vec<u8>>> {
        async move {
            let mut tx = self
                .read()
                .await
                .context("opening transaction for load_proof")?;
            let proof_height = reward_proof_height(&mut tx, height, epoch_height).await?;

            sqlx::query_scalar(
                "SELECT proof FROM reward_merkle_tree_v2_proofs WHERE height = $1 AND account = $2",
            )
            .bind(proof_height as i64)
            .bind(account)
            .fetch_optional(tx.as_mut())
            .await?
            .context(format!(
                "Missing proofs at height {proof_height} (resolved from {height})"
            ))
        }
    }

    fn load_latest_proof(
        &self,
        account: Vec<u8>,
    ) -> impl Send + Future<Output = anyhow::Result<Vec<u8>>> {
        async move {
            let mut tx = self
                .read()
                .await
                .context("opening transaction for state update")?;

            let row = sqlx::query(
                r#"
                SELECT proof
                FROM reward_merkle_tree_v2_proofs
                WHERE account = $1
                ORDER BY height DESC
                LIMIT 1
                "#,
            )
            .bind(account)
            .fetch_optional(tx.as_mut())
            .await?
            .context("Missing proofs")?;

            row.try_get::<Vec<u8>, _>("proof")
                .context("Missing field proof from row; this should never happen")
        }
    }

    fn garbage_collect(&self, height: u64) -> impl Send + Future<Output = anyhow::Result<()>> {
        async move {
            let batch_size = self.get_pruning_config().unwrap_or_default().batch_size();

            // Postgres supports improved performance by using `FOR UPDATE` in a sub-select to
            // acquire exclusive locks on visited rows, which are later deleted. SQLite does not
            // support this syntax.
            let for_update = match Db::KIND {
                DbKind::Sqlite => "",
                DbKind::Postgres => "FOR UPDATE",
            };

            // Delete batches from the merkle data table until there is nothing left to delete.
            loop {
                let mut tx = self
                    .write()
                    .await
                    .context("opening transaction for state update")?;

                let res = sqlx::query(&format!(
                    "
                    WITH delete_batch AS (
                        SELECT d.height FROM reward_merkle_tree_v2_data AS d
                            WHERE d.height < $1
                            ORDER BY d.height DESC
                            LIMIT $2
                            {for_update}
                    )
                    DELETE FROM reward_merkle_tree_v2_data AS del
                    WHERE del.height IN (SELECT * FROM delete_batch)
                "
                ))
                .bind(height as i64)
                .bind(batch_size as i64)
                .execute(tx.as_mut())
                .await?;

                hotshot_query_service::data_source::Transaction::commit(tx)
                    .await
                    .context(
                        "Transaction to garbage collect reward merkle trees from storage failed.",
                    )?;

                if res.rows_affected() == 0 {
                    break;
                } else {
                    tracing::debug!(
                        "deleted {} rows from reward_merkle_tree_v2_data",
                        res.rows_affected()
                    );
                }
            }

            // Delete batches from the proofs table until there is nothing left to delete.
            loop {
                let mut tx = self
                    .write()
                    .await
                    .context("opening transaction for state update")?;

                let res = sqlx::query(&format!(
                    "
                    WITH delete_batch AS (
                        SELECT d.height, d.account FROM reward_merkle_tree_v2_proofs AS d
                            WHERE d.height < $1
                            ORDER BY d.height, d.account DESC
                            LIMIT $2
                            {for_update}
                    )
                    DELETE FROM reward_merkle_tree_v2_proofs AS del
                    WHERE (del.height, del.account) IN (SELECT * FROM delete_batch)
                ",
                ))
                .bind(height as i64)
                .bind(batch_size as i64)
                .execute(tx.as_mut())
                .await?;

                hotshot_query_service::data_source::Transaction::commit(tx)
                    .await
                    .context("Transaction to garbage collect proofs from storage failed.")?;

                if res.rows_affected() == 0 {
                    break;
                } else {
                    tracing::debug!(
                        "deleted {} rows from reward_merkle_tree_v2_proofs",
                        res.rows_affected()
                    );
                }
            }

            Ok(())
        }
    }

    fn proof_exists(&self, height: u64) -> impl Send + Future<Output = bool> {
        async move {
            let Ok(mut tx) = self.write().await else {
                return false;
            };

            sqlx::query_as(
                r#"
                SELECT EXISTS(
                SELECT 1 FROM reward_merkle_tree_v2_proofs
                WHERE height = $1
                )
                "#,
            )
            .bind(height as i64)
            .fetch_one(tx.as_mut())
            .await
            .ok()
            .unwrap_or((false,))
            .0
        }
    }
    /// Generate and persist reward proofs for the current L1-finalized height.
    ///
    /// For V5+ (epoch rewards), the reward tree is only stored at epoch boundaries.
    /// We resolve to the nearest epoch boundary to load the tree, verify it's V5+
    /// (for V4→V5 upgrades), and store the generated proofs at the same boundary height.
    /// For V4 (per-block rewards), the tree exists at every block height.
    fn persist_reward_proofs(
        &self,
        node_state: &NodeState,
        height: u64,
        version: Version,
    ) -> impl Send + Future<Output = anyhow::Result<()>> {
        async move {
            // Only attempt to persist proofs every 30th block.
            //
            // In tests, we persist proofs at every block height so
            // reward claim tests can query proofs at arbitrary heights. This can be
            // removed once all reward claim tests are updated
            if !cfg!(any(test, feature = "testing"))
                && !(height + node_state.node_id).is_multiple_of(30)
            {
                return Ok(());
            }

            // In tests, we use the current block height directly instead
            // of querying the L1 finalized HotShot height, because test environments don't
            // deploy a light client contract
            let finalized_hotshot_height = if cfg!(any(test, feature = "testing")) {
                height
            } else {
                match node_state.finalized_hotshot_height().await {
                    Ok(h) => h,
                    Err(err) => {
                        tracing::warn!("failed to get finalized hotshot height: {err:#}");
                        return Ok(());
                    },
                }
            };

            // Resolve which height to load the reward tree from.
            // V4: tree exists at every height. V5+: only at epoch boundaries.
            let mut tree_height = finalized_hotshot_height;
            let mut proof_height = finalized_hotshot_height;
            if version >= EPOCH_REWARD_VERSION {
                let epoch_height = node_state
                    .epoch_height
                    .context("epoch_height not set in node state")?;
                let Some(boundary) = reward_proof_boundary(finalized_hotshot_height, epoch_height)
                else {
                    return Ok(());
                };
                tree_height = boundary;
                if !is_last_block(finalized_hotshot_height, epoch_height) {
                    // A loop replaying history below the boundary may not have its leaf yet, and a
                    // failed read would fail the whole state update.
                    if height < tree_height {
                        return Ok(());
                    }
                    // During V4→V5 upgrades the previous epoch boundary may be V4. The data pruner
                    // may have deleted the boundary leaf, in which case the tree load below decides.
                    let mut tx = self.read().await.context("opening read transaction")?;
                    if let Ok(leaf) = tx
                        .get_leaf(LeafId::<SeqTypes>::from(tree_height as usize))
                        .await
                        && leaf.header().version() < EPOCH_REWARD_VERSION
                    {
                        return Ok(());
                    }
                }
                proof_height = tree_height;
            }

            // The state loop stores the tree when it processes `tree_height`, so a loop replaying
            // history below the L1-finalized height has nothing to load yet.
            if height < tree_height {
                return Ok(());
            }

            if self.proof_exists(proof_height).await {
                return Ok(());
            }

            let permitted_tree = match self.load_reward_merkle_tree_v2(tree_height).await {
                Ok(tree) => tree,
                Err(err) => {
                    tracing::warn!(tree_height, "failed to load reward merkle tree: {err:#}");
                    return Ok(());
                },
            };

            let tree = permitted_tree.tree;
            let iter = tree
                .iter()
                .filter_map(|(account, balance): (&RewardAccountV2, _)| {
                    let proof = espresso_types::v0_6::RewardAccountProofV2::prove(
                        &tree,
                        (*account).into(),
                    )?;
                    let proof = RewardAccountQueryDataV2 {
                        balance: (*balance).into(),
                        proof: proof.0,
                    };
                    Some((
                        bincode::serialize(&account).ok()?,
                        bincode::serialize(&proof).ok()?,
                    ))
                });

            if let Err(err) = self.persist_proofs(proof_height, iter).await {
                tracing::warn!(proof_height, "failed to persist proofs: {err:#}");
            }

            Ok(())
        }
    }
}

/// The height whose stored reward proofs answer a request at `height`: `height` itself for a V4
/// leaf, whose proofs are stored at every height, else its epoch boundary, as V5+ stores proofs at
/// boundaries only.
///
/// A leaf at or below the data pruned height counts as V5+, so that a pruned node, which has no
/// leaves below its first block, can serve the proofs for the L1-finalized height that claims ask
/// for. Proofs are garbage collected about 5 epochs back, and this binary runs only chains at 0.6
/// or later, so a stored proof at a pruned height can be V4 only if the chain upgraded from 0.4
/// within that window.
async fn reward_proof_height<Mode: TransactionMode>(
    tx: &mut Transaction<Mode>,
    height: u64,
    epoch_height: u64,
) -> anyhow::Result<u64> {
    match tx.get_leaf(LeafId::<SeqTypes>::from(height as usize)).await {
        Ok(leaf) if leaf.header().version() < EPOCH_REWARD_VERSION => return Ok(height),
        Ok(_) => {},
        Err(err) => ensure_pruned(tx, height, err, format!("leaf {height} not available")).await?,
    }
    let boundary = reward_proof_boundary(height, epoch_height)
        .with_context(|| format!("no reward proofs at {height}: it is in the first epoch"))?;
    if boundary == height {
        return Ok(height);
    }
    match tx
        .get_leaf(LeafId::<SeqTypes>::from(boundary as usize))
        .await
    {
        Ok(leaf) => ensure!(
            leaf.header().version() >= EPOCH_REWARD_VERSION,
            "no epoch reward proofs available at boundary {boundary}"
        ),
        Err(err) => {
            let missing = format!("leaf at epoch boundary {boundary} not available");
            ensure_pruned(tx, boundary, err, missing).await?
        },
    }
    Ok(boundary)
}

/// Succeeds when the leaf at `height`, whose read failed with `err`, is at or below the data
/// pruned height: the data pruner deleted it, or a fresh pruned database never had it. Otherwise
/// returns `err` with `missing` as context. Either error keeps the leaf error.
async fn ensure_pruned<Mode, E>(
    tx: &mut Transaction<Mode>,
    height: u64,
    err: E,
    missing: String,
) -> anyhow::Result<()>
where
    Mode: TransactionMode,
    E: std::error::Error + Send + Sync + 'static,
{
    let pruned = tx.load_pruned_height().await.with_context(|| {
        format!("{missing} ({err:#}), and loading the data pruned height failed")
    })?;
    if pruned.is_some_and(|pruned| height <= pruned) {
        Ok(())
    } else {
        Err(err).context(missing)
    }
}

/// The most bytes of leaves in one leaf chain response: one network message, less room for the
/// message envelope.
pub(crate) const LEAF_CHAIN_RESPONSE_BYTES: usize = MIN_MESSAGE_LIMIT.get() - 64 * 1024;

/// The leaf chain for `height` in `storage`, cut to fit in `max_bytes` of bincode-encoded leaves.
///
/// For a new-protocol leaf this is the leaves from `height` up to the leaf the earliest
/// `Certificate2` at or above `height` finalizes. When they do not fit, the run is cut and the
/// finalizing leaf still ends it. The leaf at `height` and the finalizing leaf are always
/// returned. A legacy leaf gets the 3-chain that decides it.
///
/// SLH-DSA certificates are in digest form, even while this node has their signatures. The
/// requester verifies the signatures of the `Certificate2` alone, and the leaves by their hashes.
/// No release that runs protocol version 0.8 checks more.
pub(crate) async fn leaf_chain_within(
    storage: &SqlStorage,
    height: u64,
    max_bytes: usize,
) -> anyhow::Result<Vec<Leaf2>> {
    let mut tx = storage
        .read()
        .await
        .context(format!("opening transaction to fetch leaf at {height}"))?;
    let leaf = load_leaf(&mut tx, height)
        .await
        .context(format!("leaf {height} not available"))?;
    if leaf.block_header().version() >= NEW_PROTOCOL_VERSION {
        new_protocol_leaf_chain(&mut tx, leaf, max_bytes).await
    } else {
        legacy_leaf_chain(&mut tx, leaf).await
    }
}

/// The leaves from `leaf` up to the leaf the earliest `Certificate2` at or above it finalizes,
/// cut to fit in `max_bytes`. A cut run still ends with the finalizing leaf, so the requester
/// learns where the chain ends and asks again from the first missing height.
async fn new_protocol_leaf_chain<Mode: TransactionMode>(
    tx: &mut Transaction<Mode>,
    leaf: Leaf2,
    max_bytes: usize,
) -> anyhow::Result<Vec<Leaf2>> {
    let height = leaf.height();
    let cert2: Option<espresso_types::Certificate2<SeqTypes>> =
        tx.load_earliest_cert2(height).await?;
    let Some(cert2) = cert2 else {
        return Err(missing_cert2(tx, height).await?);
    };
    let final_height = cert2.data.block_number;
    if final_height <= height {
        return Ok(vec![leaf]);
    }
    let final_leaf = load_leaf(tx, final_height)
        .await
        .context(format!("finalizing leaf {final_height} not available"))?;

    let mut leaf_size = encoded_size(&leaf)?;
    let mut room = max_bytes
        .saturating_sub(leaf_size)
        .saturating_sub(encoded_size(&final_leaf)?);
    let mut leaves = vec![leaf];
    let mut next = height + 1;
    'read: while next < final_height {
        let end = next
            .saturating_add(read_window(room, leaf_size))
            .min(final_height);
        let rows = tx
            .get_leaf_range(next as usize..end as usize)
            .await
            .context(format!("loading leaves {next}..{end}"))?;
        for row in rows {
            let row = row.context(format!("loading leaves {next}..{end}"))?;
            let leaf = row.leaf();
            // A leaf this node lacks ends the run, and the requester asks for the rest from there.
            if leaf.height() != next {
                break 'read;
            }
            leaf_size = encoded_size(leaf)?;
            let Some(left) = room.checked_sub(leaf_size) else {
                break 'read;
            };
            room = left;
            leaves.push(leaf.clone());
            next += 1;
        }
        if next < end {
            break;
        }
    }
    leaves.push(final_leaf);
    Ok(leaves)
}

/// The error for a cert2 at `height` that is not stored, which says so if it was stripped.
async fn missing_cert2<Mode: TransactionMode>(
    tx: &mut Transaction<Mode>,
    height: u64,
) -> anyhow::Result<anyhow::Error> {
    let stripped = stripped_cert2(height, tx.load_stripped_height().await?);
    Ok(stripped.unwrap_or_else(|| anyhow!("no cert2 available for new-protocol leaf at {height}")))
}

/// The most heights read with one query while a leaf chain is built, so a chain of small leaves
/// takes few queries.
const LEAF_READ_WINDOW: u64 = 32;

/// Heights to read next: [`LEAF_READ_WINDOW`] at most, and one more than `room` holds at
/// `leaf_size`, the size of the last leaf read. A read of large leaves then stays close to what
/// can still be sent, and a read is never empty.
fn read_window(room: usize, leaf_size: usize) -> u64 {
    let fit = u64::try_from(room / leaf_size.max(1)).unwrap_or(u64::MAX);
    LEAF_READ_WINDOW.min(fit.saturating_add(1))
}

/// The 3-chain that decides the legacy `leaf`.
async fn legacy_leaf_chain<Mode: TransactionMode>(
    tx: &mut Transaction<Mode>,
    leaf: Leaf2,
) -> anyhow::Result<Vec<Leaf2>> {
    let mut h = leaf.height() + 1;
    let mut last_leaf = leaf;
    let mut chain = vec![last_leaf.clone()];

    loop {
        let lqd = tx.get_leaf((h as usize).into()).await?;
        let leaf = lqd.leaf();

        if leaf.justify_qc().view_number() == last_leaf.view_number() {
            chain.push(leaf.clone());
        } else {
            h += 1;
            continue;
        }

        // just one away from deciding
        if leaf.view_number() == last_leaf.view_number() + 1 {
            last_leaf = leaf.clone();
            h += 1;
            break;
        }
        h += 1;
        last_leaf = leaf.clone();
    }

    loop {
        let lqd = tx.get_leaf((h as usize).into()).await?;
        let leaf = lqd.leaf();
        if leaf.justify_qc().view_number() == last_leaf.view_number() {
            chain.push(leaf.clone());
            break;
        }
        h += 1;
    }

    Ok(chain)
}

/// The leaf at `height`, with its SLH-DSA certificates in digest form.
async fn load_leaf<Mode: TransactionMode>(
    tx: &mut Transaction<Mode>,
    height: u64,
) -> QueryResult<Leaf2> {
    let height = height as usize;
    let mut leaves = tx.get_leaf_range(height..=height).await?;
    let leaf: LeafQueryData<SeqTypes> = leaves.pop().ok_or(QueryError::NotFound)??;
    Ok(leaf.leaf().clone())
}

/// The size of `leaf` in a request-response message, which encodes it with bincode.
fn encoded_size(leaf: &Leaf2) -> anyhow::Result<usize> {
    Ok(usize::try_from(bincode::serialized_size(leaf)?)?)
}

impl CatchupStorage for SqlStorage {
    async fn get_reward_accounts_v1(
        &self,
        instance: &NodeState,
        height: u64,
        view: ViewNumber,
        accounts: &[RewardAccountV1],
    ) -> anyhow::Result<(RewardMerkleTreeV1, Leaf2)> {
        let mut tx = self.read().await.context(format!(
            "opening transaction to fetch v1 reward account {accounts:?}; height {height}"
        ))?;

        let block_height = NodeStorage::<SeqTypes>::block_height(&mut tx)
            .await
            .context("getting block height")? as u64;
        ensure!(
            block_height > 0,
            "cannot get accounts for height {height}: no blocks available"
        );

        // Check if we have the desired state snapshot. If so, we can load the desired accounts
        // directly.
        if height < block_height {
            load_v1_reward_accounts(self, height, accounts).await
        } else {
            let accounts: Vec<_> = accounts
                .iter()
                .map(|acct| RewardAccountV2::from(*acct))
                .collect();
            // If we do not have the exact snapshot we need, we can try going back to the last
            // snapshot we _do_ have and replaying subsequent blocks to compute the desired state.
            let (state, leaf) = reconstruct_state(
                instance,
                self,
                &mut tx,
                block_height - 1,
                view,
                &[],
                &accounts,
            )
            .await?;
            Ok((state.reward_merkle_tree_v1, leaf))
        }
    }

    async fn get_reward_accounts_v2(
        &self,
        instance: &NodeState,
        height: u64,
        view: ViewNumber,
        accounts: &[RewardAccountV2],
    ) -> anyhow::Result<(RewardMerkleTreeV2, Leaf2)> {
        let mut tx = self.read().await.context(format!(
            "opening transaction to fetch reward account {accounts:?}; height {height}"
        ))?;

        let block_height = NodeStorage::<SeqTypes>::block_height(&mut tx)
            .await
            .context("getting block height")? as u64;
        ensure!(
            block_height > 0,
            "cannot get accounts for height {height}: no blocks available"
        );

        // Check if we have the desired state snapshot. If so, we can load the desired accounts
        // directly.
        if height < block_height {
            load_reward_merkle_tree_v2(self, height)
                .await
                .map(|(permitted_tree, leaf)| (permitted_tree.tree, leaf))
        } else {
            // If we do not have the exact snapshot we need, we can try going back to the last
            // snapshot we _do_ have and replaying subsequent blocks to compute the desired state.
            let (state, leaf) = reconstruct_state(
                instance,
                self,
                &mut tx,
                block_height - 1,
                view,
                &[],
                accounts,
            )
            .await?;
            Ok((state.reward_merkle_tree_v2, leaf))
        }
    }

    async fn get_accounts(
        &self,
        instance: &NodeState,
        height: u64,
        view: ViewNumber,
        accounts: &[FeeAccount],
    ) -> anyhow::Result<(FeeMerkleTree, Leaf2)> {
        let mut tx = self.read().await.context(format!(
            "opening transaction to fetch account {accounts:?}; height {height}"
        ))?;

        let block_height = NodeStorage::<SeqTypes>::block_height(&mut tx)
            .await
            .context("getting block height")? as u64;
        ensure!(
            block_height > 0,
            "cannot get accounts for height {height}: no blocks available"
        );

        // Check if we have the desired state snapshot. If so, we can load the desired accounts
        // directly.
        if height < block_height {
            load_accounts(&mut tx, height, accounts).await
        } else {
            // If we do not have the exact snapshot we need, we can try going back to the last
            // snapshot we _do_ have and replaying subsequent blocks to compute the desired state.
            let (state, leaf) = reconstruct_state(
                instance,
                self,
                &mut tx,
                block_height - 1,
                view,
                accounts,
                &[],
            )
            .await?;
            Ok((state.fee_merkle_tree, leaf))
        }
    }

    async fn get_accounts_at(
        &self,
        height: u64,
        root: FeeMerkleCommitment,
        accounts: &[FeeAccount],
    ) -> anyhow::Result<FeeMerkleTree> {
        let mut tx = self.read().await.context(format!(
            "opening transaction to fetch account {accounts:?}; height {height}"
        ))?;
        load_accounts_at(&mut tx, height, root, accounts).await
    }

    async fn get_frontier(
        &self,
        instance: &NodeState,
        height: u64,
        view: ViewNumber,
    ) -> anyhow::Result<BlocksFrontier> {
        let mut tx = self.read().await.context(format!(
            "opening transaction to fetch frontier at height {height}"
        ))?;

        let block_height = NodeStorage::<SeqTypes>::block_height(&mut tx)
            .await
            .context("getting block height")? as u64;
        ensure!(
            block_height > 0,
            "cannot get frontier for height {height}: no blocks available"
        );

        // Check if we have the desired state snapshot. If so, we can load the desired frontier
        // directly.
        if height < block_height {
            load_frontier(&mut tx, height).await
        } else {
            // If we do not have the exact snapshot we need, we can try going back to the last
            // snapshot we _do_ have and replaying subsequent blocks to compute the desired state.
            let (state, _) =
                reconstruct_state(instance, self, &mut tx, block_height - 1, view, &[], &[])
                    .await?;
            match state.block_merkle_tree.lookup(height - 1) {
                LookupResult::Ok(_, proof) => Ok(proof),
                _ => {
                    bail!(
                        "state snapshot {view:?},{height} was found but does not contain frontier \
                         at height {}; this should not be possible",
                        height - 1
                    );
                },
            }
        }
    }

    async fn get_frontier_at(
        &self,
        height: u64,
        root: BlockMerkleCommitment,
    ) -> anyhow::Result<BlocksFrontier> {
        let mut tx = self.read().await.context(format!(
            "opening transaction to fetch frontier at height {height}"
        ))?;
        load_frontier_at(&mut tx, height, root).await
    }

    async fn get_chain_config(
        &self,
        commitment: Commitment<ChainConfig>,
    ) -> anyhow::Result<ChainConfig> {
        let mut tx = self.read().await.context(format!(
            "opening transaction to fetch chain config {commitment}"
        ))?;
        load_chain_config(&mut tx, commitment).await
    }

    async fn get_leaf_chain(&self, height: u64) -> anyhow::Result<Vec<Leaf2>> {
        leaf_chain_within(self, height, LEAF_CHAIN_RESPONSE_BYTES).await
    }

    async fn load_cert2(
        &self,
        height: u64,
    ) -> anyhow::Result<Option<espresso_types::Certificate2<SeqTypes>>> {
        let mut tx = self
            .read()
            .await
            .context("opening transaction to fetch cert2")?;
        let cert2 = tx.load_cert2(height).await?;
        if cert2.is_none()
            && let Some(err) = stripped_cert2(height, tx.load_stripped_height().await?)
        {
            return Err(err);
        }
        Ok(cert2)
    }

    async fn get_leaf(&self, height: u64) -> anyhow::Result<Leaf2> {
        let mut tx = self
            .read()
            .await
            .context(format!("opening transaction to fetch leaf at {height}"))?;
        let lqd = tx
            .get_leaf((height as usize).into())
            .await
            .context(format!("leaf {height} not available"))?;
        Ok(lqd.leaf().clone())
    }

    /// The tree is stored only at the heights it changed, so the latest row at or below `height`
    /// may be an older epoch's: it is served only if it matches the header at `height`.
    async fn load_serialized_reward_merkle_tree_v2(&self, height: u64) -> anyhow::Result<Vec<u8>> {
        let tree_bytes = self.load_latest_tree(height).await?;
        let tree_data = bincode::deserialize::<RewardMerkleTreeV2Data>(&tree_bytes)
            .context("Failed to deserialize RewardMerkleTreeV2 from storage")?;
        let tree = PermittedRewardMerkleTreeV2::try_from_kv_set(tree_data.balances)
            .await
            .context("Failed to reconstruct reward merkle tree from storage")?;
        let leaf = CatchupStorage::get_leaf(self, height).await?;
        let either::Either::Right(expected_root) = leaf.block_header().reward_merkle_tree_root()
        else {
            bail!("header {height} has no V2 reward merkle tree");
        };
        ensure!(
            tree.tree.commitment() == expected_root,
            "the reward merkle tree in storage at or below height {height} is from an older epoch"
        );
        Ok(tree_bytes)
    }
}

impl RewardMerkleTreeDataSource for DataSource {
    async fn load_v1_reward_account_proof(
        &self,
        height: u64,
        account: RewardAccountV1,
    ) -> anyhow::Result<RewardAccountQueryDataV1> {
        self.as_ref()
            .load_v1_reward_account_proof(height, account)
            .await
    }

    fn persist_tree(
        &self,
        height: u64,
        merkle_tree: Vec<u8>,
    ) -> impl Send + Future<Output = anyhow::Result<()>> {
        async move { self.as_ref().persist_tree(height, merkle_tree).await }
    }

    fn load_tree(&self, height: u64) -> impl Send + Future<Output = anyhow::Result<Vec<u8>>> {
        async move { self.as_ref().load_tree(height).await }
    }

    fn load_latest_tree(
        &self,
        height: u64,
    ) -> impl Send + Future<Output = anyhow::Result<Vec<u8>>> {
        async move { self.as_ref().load_latest_tree(height).await }
    }

    fn garbage_collect(&self, height: u64) -> impl Send + Future<Output = anyhow::Result<()>> {
        async move { self.as_ref().garbage_collect(height).await }
    }

    fn persist_proofs(
        &self,
        height: u64,
        proofs: impl Iterator<Item = (Vec<u8>, Vec<u8>)> + Send,
    ) -> impl Send + Future<Output = anyhow::Result<()>> {
        async move { self.as_ref().persist_proofs(height, proofs).await }
    }

    fn load_proof(
        &self,
        height: u64,
        account: Vec<u8>,
        epoch_height: u64,
    ) -> impl Send + Future<Output = anyhow::Result<Vec<u8>>> {
        async move {
            self.as_ref()
                .load_proof(height, account, epoch_height)
                .await
        }
    }

    fn load_latest_proof(
        &self,
        account: Vec<u8>,
    ) -> impl Send + Future<Output = anyhow::Result<Vec<u8>>> {
        async move { self.as_ref().load_latest_proof(account).await }
    }

    fn proof_exists(&self, height: u64) -> impl Send + Future<Output = bool> {
        async move { self.as_ref().proof_exists(height).await }
    }

    fn persist_reward_proofs(
        &self,
        node_state: &NodeState,
        height: u64,
        version: Version,
    ) -> impl Send + Future<Output = anyhow::Result<()>> {
        async move {
            self.as_ref()
                .persist_reward_proofs(node_state, height, version)
                .await
        }
    }
}

// A module of its own so `RequestStorage` is not in scope where `CatchupStorage` methods are
// called by name on this type.
mod request_storage {
    use std::fmt;

    use async_trait::async_trait;
    use espresso_types::{
        BlockMerkleTree, Certificate2, ChainConfig, FeeAccount, FeeMerkleTree, Header, Leaf2,
        NodeState,
        v0_3::{RewardAccountV1, RewardMerkleTreeV1},
        v0_4::{RewardAccountV2, RewardMerkleTreeV2},
    };
    use hotshot_query_service::{
        Error, QueryError, QueryResult,
        data_source::{
            VersionedDataSource as _,
            storage::{
                AvailabilityStorage as _, MerklizedStateHeightStorage as _,
                MerklizedStateStorage as _, SerializableRetry as _,
            },
        },
        merklized_state::Snapshot,
        node::BlockId,
        serializable_retry,
    };
    use hotshot_types::data::{VidShare, ViewNumber};
    use jf_merkle_tree_compat::MerkleTreeScheme as _;
    use light_client::consensus::header::HeaderProof;

    use super::SqlStorage;
    use crate::{
        SeqTypes,
        api::{
            BlocksFrontier, RewardMerkleTreeDataSource,
            light_client::{BlockMerkleProof, HeaderProofReads, header_proof},
        },
        catchup::CatchupStorage,
        request_response::data_source::RequestStorage,
    };

    #[async_trait]
    impl RequestStorage for SqlStorage {
        async fn get_accounts(
            &self,
            instance: &NodeState,
            height: u64,
            view: ViewNumber,
            accounts: &[FeeAccount],
        ) -> anyhow::Result<(FeeMerkleTree, Leaf2)> {
            CatchupStorage::get_accounts(self, instance, height, view, accounts).await
        }

        async fn get_reward_accounts_v1(
            &self,
            instance: &NodeState,
            height: u64,
            view: ViewNumber,
            accounts: &[RewardAccountV1],
        ) -> anyhow::Result<(RewardMerkleTreeV1, Leaf2)> {
            CatchupStorage::get_reward_accounts_v1(self, instance, height, view, accounts).await
        }

        async fn get_reward_accounts_v2(
            &self,
            instance: &NodeState,
            height: u64,
            view: ViewNumber,
            accounts: &[RewardAccountV2],
        ) -> anyhow::Result<(RewardMerkleTreeV2, Leaf2)> {
            CatchupStorage::get_reward_accounts_v2(self, instance, height, view, accounts).await
        }

        async fn get_frontier(
            &self,
            instance: &NodeState,
            height: u64,
            view: ViewNumber,
        ) -> anyhow::Result<BlocksFrontier> {
            CatchupStorage::get_frontier(self, instance, height, view).await
        }

        async fn get_chain_config(
            &self,
            commitment: committable::Commitment<ChainConfig>,
        ) -> anyhow::Result<ChainConfig> {
            CatchupStorage::get_chain_config(self, commitment).await
        }

        async fn get_leaf_chain(&self, height: u64) -> anyhow::Result<Vec<Leaf2>> {
            CatchupStorage::get_leaf_chain(self, height).await
        }

        async fn load_cert2(&self, height: u64) -> anyhow::Result<Option<Certificate2<SeqTypes>>> {
            CatchupStorage::load_cert2(self, height).await
        }

        async fn load_tree(&self, height: u64) -> anyhow::Result<Vec<u8>> {
            RewardMerkleTreeDataSource::load_tree(self, height).await
        }

        async fn get_vid_share(&self, block_number: u64) -> anyhow::Result<VidShare> {
            let id = hotshot_query_service::node::BlockId::Number(block_number as usize);
            Ok(SqlStorage::get_vid_share::<SeqTypes>(self, id).await?)
        }

        async fn get_header_proof(&self, root: u64, height: u64) -> anyhow::Result<HeaderProof> {
            Ok(header_proof(self, root, BlockId::Number(height as usize)).await?)
        }
    }

    /// Local reads only: a header missing from storage is an error, never fetched from peers.
    /// Reads are retried on serialization conflicts.
    #[async_trait]
    impl HeaderProofReads for SqlStorage {
        async fn header(&self, id: BlockId<SeqTypes>) -> Result<Header, Error> {
            serializable_retry!(self, || async {
                let mut tx = self
                    .read()
                    .await
                    .map_err(|err| query_error(storage_query_error(err)))?;
                tx.get_header(id).await.map_err(query_error)
            })
            .await
        }

        async fn block_path(&self, index: u64, height: u64) -> QueryResult<BlockMerkleProof> {
            serializable_retry!(self, || async {
                let mut tx = self.read().await.map_err(storage_query_error)?;
                tx.get_path(
                    Snapshot::<SeqTypes, BlockMerkleTree, { BlockMerkleTree::ARITY }>::Index(index),
                    height,
                )
                .await
            })
            .await
        }

        async fn last_state_height(&self) -> QueryResult<usize> {
            serializable_retry!(self, || async {
                let mut tx = self.read().await.map_err(storage_query_error)?;
                tx.get_last_state_height().await
            })
            .await
        }
    }

    /// A failure to open a read transaction.
    fn storage_query_error(err: impl fmt::Display) -> QueryError {
        QueryError::Error {
            message: err.to_string(),
        }
    }

    fn query_error(err: QueryError) -> Error {
        Error::Custom {
            message: err.to_string(),
            status: err.status(),
        }
    }
}

impl CatchupStorage for DataSource {
    async fn get_accounts(
        &self,
        instance: &NodeState,
        height: u64,
        view: ViewNumber,
        accounts: &[FeeAccount],
    ) -> anyhow::Result<(FeeMerkleTree, Leaf2)> {
        self.as_ref()
            .get_accounts(instance, height, view, accounts)
            .await
    }

    async fn get_accounts_at(
        &self,
        height: u64,
        root: FeeMerkleCommitment,
        accounts: &[FeeAccount],
    ) -> anyhow::Result<FeeMerkleTree> {
        self.as_ref().get_accounts_at(height, root, accounts).await
    }

    async fn get_reward_accounts_v2(
        &self,
        instance: &NodeState,
        height: u64,
        view: ViewNumber,
        accounts: &[RewardAccountV2],
    ) -> anyhow::Result<(RewardMerkleTreeV2, Leaf2)> {
        self.as_ref()
            .get_reward_accounts_v2(instance, height, view, accounts)
            .await
    }

    async fn get_reward_accounts_v1(
        &self,
        instance: &NodeState,
        height: u64,
        view: ViewNumber,
        accounts: &[RewardAccountV1],
    ) -> anyhow::Result<(RewardMerkleTreeV1, Leaf2)> {
        self.as_ref()
            .get_reward_accounts_v1(instance, height, view, accounts)
            .await
    }

    async fn get_frontier(
        &self,
        instance: &NodeState,
        height: u64,
        view: ViewNumber,
    ) -> anyhow::Result<BlocksFrontier> {
        self.as_ref().get_frontier(instance, height, view).await
    }

    async fn get_frontier_at(
        &self,
        height: u64,
        root: BlockMerkleCommitment,
    ) -> anyhow::Result<BlocksFrontier> {
        self.as_ref().get_frontier_at(height, root).await
    }

    async fn get_chain_config(
        &self,
        commitment: Commitment<ChainConfig>,
    ) -> anyhow::Result<ChainConfig> {
        self.as_ref().get_chain_config(commitment).await
    }
    async fn get_leaf_chain(&self, height: u64) -> anyhow::Result<Vec<Leaf2>> {
        self.as_ref().get_leaf_chain(height).await
    }

    async fn load_cert2(
        &self,
        height: u64,
    ) -> anyhow::Result<Option<espresso_types::Certificate2<SeqTypes>>> {
        self.as_ref().load_cert2(height).await
    }

    async fn get_leaf(&self, height: u64) -> anyhow::Result<Leaf2> {
        self.as_ref().get_leaf(height).await
    }

    async fn load_serialized_reward_merkle_tree_v2(&self, height: u64) -> anyhow::Result<Vec<u8>> {
        self.as_ref()
            .load_serialized_reward_merkle_tree_v2(height)
            .await
    }
}

#[async_trait]
impl ChainConfigPersistence for Transaction<Write> {
    async fn insert_chain_config(&mut self, chain_config: ChainConfig) -> anyhow::Result<()> {
        let commitment = chain_config.commitment();
        let data = bincode::serialize(&chain_config)?;
        self.upsert(
            "chain_config",
            ["commitment", "data"],
            ["commitment"],
            [(commitment.to_string(), data)],
        )
        .await
    }
}

impl crate::api::data_source::PruningDataSource for SqlStorage {
    async fn get_oldest_block(
        &self,
    ) -> anyhow::Result<Option<hotshot_query_service::availability::BlockQueryData<SeqTypes>>> {
        let mut tx = self
            .read()
            .await
            .context("opening transaction to fetch oldest block")?;
        let row = sqlx::query("SELECT MIN(height) AS height FROM header")
            .fetch_one(tx.as_mut())
            .await
            .context("failed to query oldest block height")?;
        let height: Option<i64> = row.try_get("height")?;
        match height {
            None => Ok(None),
            Some(h) => {
                let h = usize::try_from(h).context("block height out of range")?;
                Ok(Some(
                    tx.get_block(hotshot_query_service::availability::BlockId::<SeqTypes>::from(h))
                        .await
                        .context(format!("block {h} not available"))?,
                ))
            },
        }
    }

    async fn get_oldest_leaf(
        &self,
    ) -> anyhow::Result<Option<hotshot_query_service::availability::LeafQueryData<SeqTypes>>> {
        let mut tx = self
            .read()
            .await
            .context("opening transaction to fetch oldest leaf")?;
        let row = sqlx::query("SELECT MIN(height) AS height FROM leaf2")
            .fetch_one(tx.as_mut())
            .await
            .context("failed to query oldest leaf height")?;
        let height: Option<i64> = row.try_get("height")?;
        match height {
            None => Ok(None),
            Some(h) => {
                let h = usize::try_from(h).context("leaf height out of range")?;
                Ok(Some(
                    tx.get_leaf(LeafId::<SeqTypes>::from(h))
                        .await
                        .context(format!("leaf {h} not available"))?,
                ))
            },
        }
    }
}

impl crate::api::data_source::DatabaseMetadataSource for SqlStorage {
    async fn get_table_sizes(&self) -> anyhow::Result<Vec<espresso_api::v1::database::TableSize>> {
        let mut tx = self
            .read()
            .await
            .context("opening transaction to fetch table sizes")?;

        if Db::KIND == DbKind::Postgres {
            let query = r#"
                SELECT
                    schemaname || '.' || relname AS table_name,
                    n_live_tup AS row_count,
                    pg_total_relation_size(relid) AS total_size_bytes
                FROM pg_stat_user_tables
                ORDER BY pg_total_relation_size(relid) DESC
            "#;

            let rows = sqlx::query(query)
                .fetch_all(tx.as_mut())
                .await
                .context("failed to query table sizes")?;

            let mut table_sizes = Vec::new();
            for row in rows {
                let table_name: String = row.try_get("table_name")?;
                let row_count: i64 = row.try_get("row_count").unwrap_or(-1);
                let total_size_bytes: Option<i64> = row.try_get("total_size_bytes").ok();

                table_sizes.push(espresso_api::v1::database::TableSize {
                    table_name,
                    row_count,
                    total_size_bytes,
                });
            }

            Ok(table_sizes)
        } else {
            // First, get all table names from sqlite_master
            let table_names_query = r#"
                SELECT name
                FROM sqlite_master
                WHERE type = 'table'
                AND name NOT LIKE 'sqlite_%'
                ORDER BY name
            "#;

            let table_rows = sqlx::query(table_names_query)
                .fetch_all(tx.as_mut())
                .await
                .context("failed to query table names")?;

            let mut table_sizes = Vec::new();

            // For each table, get the row count
            for row in table_rows {
                let table_name: String = row.try_get("name")?;

                // Run SELECT COUNT(*) for this specific table
                // Use format! here since we need to dynamically insert the table name
                let count_query = format!("SELECT COUNT(*) as count FROM \"{}\"", table_name);
                let count_row = sqlx::query(&count_query)
                    .fetch_one(tx.as_mut())
                    .await
                    .context(format!(
                        "failed to query row count for table {}",
                        table_name
                    ))?;

                let row_count: i64 = count_row.try_get("count").unwrap_or(0);

                table_sizes.push(espresso_api::v1::database::TableSize {
                    table_name,
                    row_count,
                    total_size_bytes: None,
                });
            }

            Ok(table_sizes)
        }
    }

    async fn get_migration_status(
        &self,
    ) -> anyhow::Result<Vec<espresso_api::v1::database::MigrationStatus>> {
        let mut tx = self
            .read()
            .await
            .context("opening transaction to fetch migration status")?;

        type MigrationStatusRow = (
            String,
            chrono::DateTime<chrono::Utc>,
            Option<chrono::DateTime<chrono::Utc>>,
            Option<i64>,
        );

        let rows: Vec<MigrationStatusRow> = sqlx::query_as(
            "SELECT name, started_at, completed_at, last_offset FROM deferred_migrations ORDER BY \
             started_at",
        )
        .fetch_all(tx.as_mut())
        .await
        .context("failed to query deferred_migrations")?;

        Ok(rows
            .into_iter()
            .map(|(name, started_at, completed_at, last_offset)| {
                espresso_api::v1::database::MigrationStatus {
                    name,
                    started_at,
                    completed_at,
                    last_offset,
                }
            })
            .collect())
    }
}

impl crate::api::data_source::DatabaseMetadataSource for DataSource {
    async fn get_table_sizes(&self) -> anyhow::Result<Vec<espresso_api::v1::database::TableSize>> {
        self.as_ref().get_table_sizes().await
    }

    async fn get_migration_status(
        &self,
    ) -> anyhow::Result<Vec<espresso_api::v1::database::MigrationStatus>> {
        self.as_ref().get_migration_status().await
    }
}

impl crate::api::data_source::PruningDataSource for DataSource {
    async fn get_oldest_block(
        &self,
    ) -> anyhow::Result<Option<hotshot_query_service::availability::BlockQueryData<SeqTypes>>> {
        self.as_ref().get_oldest_block().await
    }

    async fn get_oldest_leaf(
        &self,
    ) -> anyhow::Result<Option<hotshot_query_service::availability::LeafQueryData<SeqTypes>>> {
        self.as_ref().get_oldest_leaf().await
    }
}

async fn load_frontier<Mode: TransactionMode>(
    tx: &mut Transaction<Mode>,
    height: u64,
) -> anyhow::Result<BlocksFrontier> {
    tx.get_path(
        Snapshot::<SeqTypes, BlockMerkleTree, { BlockMerkleTree::ARITY }>::Index(height),
        height
            .checked_sub(1)
            .ok_or(anyhow::anyhow!("Subtract with overflow ({height})!"))?,
    )
    .await
    .context(format!("fetching frontier at height {height}"))
}

/// Load the frontier from the snapshot at `height` whose root is `root`, without reading the header
/// at `height`.
async fn load_frontier_at<Mode: TransactionMode>(
    tx: &mut Transaction<Mode>,
    height: u64,
    root: BlockMerkleCommitment,
) -> anyhow::Result<BlocksFrontier> {
    tx.get_path_at::<SeqTypes, BlockMerkleTree, { BlockMerkleTree::ARITY }>(
        height,
        root,
        height
            .checked_sub(1)
            .ok_or(anyhow::anyhow!("Subtract with overflow ({height})!"))?,
    )
    .await
    .context(format!("fetching frontier at height {height}"))
}

async fn load_v1_reward_accounts(
    db: &SqlStorage,
    height: u64,
    accounts: &[RewardAccountV1],
) -> anyhow::Result<(RewardMerkleTreeV1, Leaf2)> {
    // Open a new read transaction to get the leaf
    let mut tx = db
        .read()
        .await
        .with_context(|| "failed to open read transaction")?;

    // Get the leaf from the database
    let leaf = tx
        .get_leaf(LeafId::<SeqTypes>::from(height as usize))
        .await
        .context(format!("leaf {height} not available"))?;
    let header = leaf.header();

    if header.version() < EPOCH_VERSION || header.version() >= DRB_AND_HEADER_UPGRADE_VERSION {
        return Ok((
            RewardMerkleTreeV1::new(REWARD_MERKLE_TREE_V1_HEIGHT),
            leaf.leaf().clone(),
        ));
    }

    // Get the merkle root from the header and create a snapshot from it
    let merkle_root = header.reward_merkle_tree_root().unwrap_left();
    let mut snapshot = RewardMerkleTreeV1::from_commitment(merkle_root);

    // Create a bounded join set with 10 concurrent tasks
    let mut join_set = BoundedJoinSet::new(10);

    // Create a map from task ID to account
    let mut task_id_to_account = HashMap::new();

    // Loop through each account, spawning a task to get the path for the account
    for account in accounts {
        // Clone things we will need in the closure
        let db_clone = db.clone();
        let account_clone = *account;
        let header_height = header.height();

        // Create the closure that will get the path for the account
        let func = async move {
            // Open a new transaction
            let mut tx = db_clone
                .read()
                .await
                .with_context(|| "failed to open read transaction")?;

            // Get the path for the account
            let proof = tx
                .get_path(
                    Snapshot::<SeqTypes, RewardMerkleTreeV1, { RewardMerkleTreeV1::ARITY }>::Index(
                        header_height,
                    ),
                    account_clone,
                )
                .await
                .with_context(|| {
                    format!(
                        "failed to get path for v1 reward account {account_clone:?}; height \
                         {height}"
                    )
                })?;

            Ok::<_, anyhow::Error>(proof)
        };

        // Spawn the task
        let id = join_set.spawn(func).id();

        // Add the task ID to the account map
        task_id_to_account.insert(id, account);
    }

    // Wait for each task to complete
    while let Some(result) = join_set.join_next_with_id().await {
        // Get the inner result (past the join error)
        let (id, result) = result.with_context(|| "failed to join task")?;

        // Get the proof from the result
        let proof = result?;

        // Get the account from the task ID to account map
        let account = task_id_to_account
            .remove(&id)
            .with_context(|| "task ID for spawned task not found")?;

        match proof.proof.first().with_context(|| {
            format!("empty proof for v1 reward account {account:?}; height {height}")
        })? {
            MerkleNode::Leaf { pos, elem, .. } => {
                snapshot.remember(*pos, *elem, proof)?;
            },
            MerkleNode::Empty => {
                snapshot.non_membership_remember(*account, proof)?;
            },
            _ => {
                bail!("invalid proof for v1 reward account {account:?}; height {height}");
            },
        }
    }

    Ok((snapshot, leaf.leaf().clone()))
}

/// Loads reward accounts for new reward merkle tree (V4).
async fn load_reward_merkle_tree_v2(
    db: &SqlStorage,
    height: u64,
) -> anyhow::Result<(PermittedRewardMerkleTreeV2, Leaf2)> {
    // Open a new read transaction to get the leaf
    let mut tx = db
        .read()
        .await
        .with_context(|| "failed to open read transaction")?;

    // Get the leaf from the database
    let leaf = tx
        .get_leaf(LeafId::<SeqTypes>::from(height as usize))
        .await
        .with_context(|| format!("leaf {height} not available"))?;

    let snapshot = db.load_reward_merkle_tree_v2(height).await?;

    Ok((snapshot, leaf.leaf().clone()))
}

async fn load_accounts<Mode: TransactionMode>(
    tx: &mut Transaction<Mode>,
    height: u64,
    accounts: &[FeeAccount],
) -> anyhow::Result<(FeeMerkleTree, Leaf2)> {
    let leaf = tx
        .get_leaf(LeafId::<SeqTypes>::from(height as usize))
        .await
        .context(format!("leaf {height} not available"))?;
    let header = leaf.header();
    let snapshot =
        load_accounts_at(tx, header.height(), header.fee_merkle_tree_root(), accounts).await?;
    Ok((snapshot, leaf.leaf().clone()))
}

/// Load `accounts` from the snapshot at `height` whose root is `root`, without reading the leaf or
/// header at `height`.
async fn load_accounts_at<Mode: TransactionMode>(
    tx: &mut Transaction<Mode>,
    height: u64,
    root: FeeMerkleCommitment,
    accounts: &[FeeAccount],
) -> anyhow::Result<FeeMerkleTree> {
    let mut snapshot = FeeMerkleTree::from_commitment(root);
    for account in accounts {
        let proof = tx
            .get_path_at::<SeqTypes, FeeMerkleTree, { FeeMerkleTree::ARITY }>(
                height, root, *account,
            )
            .await
            .context(format!("fetching account {account}; height {height}"))?;
        match proof.proof.first().context(format!(
            "empty proof for account {account}; height {height}"
        ))? {
            MerkleNode::Leaf { pos, elem, .. } => {
                snapshot.remember(*pos, *elem, proof)?;
            },
            MerkleNode::Empty => {
                snapshot.non_membership_remember(*account, proof)?;
            },
            _ => {
                bail!("Invalid proof");
            },
        }
    }

    Ok(snapshot)
}

async fn load_chain_config<Mode: TransactionMode>(
    tx: &mut Transaction<Mode>,
    commitment: Commitment<ChainConfig>,
) -> anyhow::Result<ChainConfig> {
    let (data,) = query_as::<(Vec<u8>,)>("SELECT data from chain_config where commitment = $1")
        .bind(commitment.to_string())
        .fetch_one(tx.as_mut())
        .await
        .unwrap();

    bincode::deserialize(&data[..]).context("failed to deserialize")
}

/// Reconstructs the `ValidatedState` from a specific block height up to a given view.
///
/// This loads all required fee and reward accounts into the Merkle tree before applying the
/// State Transition Function (STF), preventing recursive catchup during STF replay.
///
/// Note: Even if the primary goal is to catch up the block Merkle tree,
/// fee and reward header dependencies must still be present beforehand
/// This is because reconstructing the `ValidatedState` involves replaying the STF over a
/// range of leaves, and the STF requires all associated data to be present in the `ValidatedState`;
/// otherwise, it will attempt to trigger catchup itself.
#[tracing::instrument(skip(instance, db, tx))]
pub(crate) async fn reconstruct_state<Mode: TransactionMode>(
    instance: &NodeState,
    db: &SqlStorage,
    tx: &mut Transaction<Mode>,
    from_height: u64,
    to_view: ViewNumber,
    fee_accounts: &[FeeAccount],
    reward_accounts: &[RewardAccountV2],
) -> anyhow::Result<(ValidatedState, Leaf2)> {
    tracing::info!("attempting to reconstruct fee state");
    let from_leaf = tx
        .get_leaf((from_height as usize).into())
        .await
        .context(format!("leaf {from_height} not available"))?;
    let from_leaf: Leaf2 = from_leaf.leaf().clone();
    ensure!(
        from_leaf.view_number() < to_view,
        "state reconstruction: starting state {:?} must be before ending state {to_view:?}",
        from_leaf.view_number(),
    );

    // Get the sequence of headers we will be applying to compute the latest state.
    let mut leaves = VecDeque::new();
    let to_leaf = get_leaf_from_proposal(tx, "view = $1", &(to_view.u64() as i64))
        .await
        .context(format!(
            "unable to reconstruct state because leaf {to_view:?} is not available"
        ))?;
    let mut parent = to_leaf.parent_commitment();
    tracing::debug!(?to_leaf, ?parent, view = ?to_view, "have required leaf");
    leaves.push_front(to_leaf.clone());
    while parent != Committable::commit(&from_leaf) {
        let leaf = get_leaf_from_proposal(tx, "leaf_hash = $1", &parent.to_string())
            .await
            .context(format!(
                "unable to reconstruct state because leaf {parent} is not available"
            ))?;
        parent = leaf.parent_commitment();
        tracing::debug!(?leaf, ?parent, "have required leaf");
        leaves.push_front(leaf);
    }

    // Get the initial state.
    let mut parent = from_leaf;
    let mut state = ValidatedState::from_header(parent.block_header());

    // Pre-load the state with the accounts we care about to ensure they will be present in the
    // final state.
    let mut catchup = NullStateCatchup::default();

    let mut fee_accounts = fee_accounts.iter().copied().collect::<HashSet<_>>();
    // Add in all the accounts we will need to replay any of the headers, to ensure that we don't
    // need to do catchup recursively.
    tracing::info!(
        "reconstructing fee accounts state for from height {from_height} to view {to_view}"
    );

    let dependencies =
        fee_header_dependencies(&mut catchup, tx, instance, &parent, &leaves).await?;
    fee_accounts.extend(dependencies);
    let fee_accounts = fee_accounts.into_iter().collect::<Vec<_>>();
    state.fee_merkle_tree = load_accounts(tx, from_height, &fee_accounts)
        .await
        .context("unable to reconstruct state because accounts are not available at origin")?
        .0;
    ensure!(
        state.fee_merkle_tree.commitment() == parent.block_header().fee_merkle_tree_root(),
        "loaded fee state does not match parent header"
    );

    tracing::info!(
        "reconstructing reward accounts for from height {from_height} to view {to_view}"
    );

    let mut reward_accounts = reward_accounts.iter().copied().collect::<HashSet<_>>();

    // Collect all reward account dependencies needed for replaying the STF.
    // These accounts must be preloaded into the reward Merkle tree to prevent recursive catchups.
    let dependencies = reward_header_dependencies(instance, &leaves).await?;
    reward_accounts.extend(dependencies);
    let reward_accounts = reward_accounts.into_iter().collect::<Vec<_>>();

    // Load all required reward accounts and update the reward Merkle tree.
    match parent.block_header().reward_merkle_tree_root() {
        either::Either::Left(expected_root) => {
            let accts = reward_accounts
                .into_iter()
                .map(RewardAccountV1::from)
                .collect::<Vec<_>>();
            state.reward_merkle_tree_v1 = load_v1_reward_accounts(db, from_height, &accts)
                .await
                .context(
                    "unable to reconstruct state because v1 reward accounts are not available at \
                     origin",
                )?
                .0;
            ensure!(
                state.reward_merkle_tree_v1.commitment() == expected_root,
                "loaded v1 reward state does not match parent header"
            );
        },
        either::Either::Right(expected_root) => {
            let version = parent.block_header().version();
            let epoch_height = instance
                .epoch_height
                .context("epoch_height not set but parent has V2 reward tree")?;

            // V5+ only stores the reward merkle tree at epoch's last block, so if we're
            // reconstructing at a non boundary height there is no row at from_height.
            // Load the latest tree instead
            // the commitment check below will catch it if
            // we ended up with a tree from an older epoch.
            // But this should never happen as we don't garbage collect the latest tree
            if version >= EPOCH_REWARD_VERSION && !is_last_block(from_height, epoch_height) {
                let tree = db
                    .load_latest_reward_merkle_tree_v2(from_height)
                    .await
                    .context("RewardMerkleTreeV2 not available at or below origin")?;
                state.reward_merkle_tree_v2 = tree.tree;
            } else {
                state.reward_merkle_tree_v2 = load_reward_merkle_tree_v2(db, from_height)
                    .await
                    .context("RewardMerkleTreeV2 not available at origin")?
                    .0
                    .tree;
            }
            ensure!(
                state.reward_merkle_tree_v2.commitment() == expected_root,
                "loaded reward state does not match parent header"
            );
        },
    }

    // We need the blocks frontier as well, to apply the STF.
    let frontier = load_frontier(tx, from_height)
        .await
        .context("unable to reconstruct state because frontier is not available at origin")?;
    match frontier
        .proof
        .first()
        .context("empty proof for frontier at origin")?
    {
        MerkleNode::Leaf { pos, elem, .. } => state
            .block_merkle_tree
            .remember(*pos, *elem, frontier)
            .context("failed to remember frontier")?,
        _ => bail!("invalid frontier proof"),
    }

    // Apply subsequent headers to compute the later state.
    for proposal in leaves {
        state = compute_state_update(&state, instance, &catchup, &parent, &proposal)
            .await
            .context(format!(
                "unable to reconstruct state because state update {} failed",
                proposal.height(),
            ))?
            .0;
        parent = proposal;
    }

    tracing::info!(from_height, ?to_view, "successfully reconstructed state");
    Ok((state, to_leaf))
}

/// Get the dependencies needed to apply the STF to the given list of headers.
///
/// Returns
/// * A state catchup implementation seeded with all the chain configs required to apply the headers
///   in `leaves`
/// * The set of accounts that must be preloaded to apply these headers
async fn fee_header_dependencies<Mode: TransactionMode>(
    catchup: &mut NullStateCatchup,
    tx: &mut Transaction<Mode>,
    instance: &NodeState,
    mut parent: &Leaf2,
    leaves: impl IntoIterator<Item = &Leaf2>,
) -> anyhow::Result<HashSet<FeeAccount>> {
    let mut accounts = HashSet::default();

    for proposal in leaves {
        let header = proposal.block_header();
        let height = header.height();
        let view = proposal.view_number();
        tracing::debug!(height, ?view, "fetching dependencies for proposal");

        let header_cf = header.chain_config();
        let chain_config = if header_cf.commit() == instance.chain_config.commit() {
            instance.chain_config
        } else {
            match header_cf.resolve() {
                Some(cf) => cf,
                None => {
                    tracing::info!(
                        height,
                        ?view,
                        commit = %header_cf.commit(),
                        "chain config not available, attempting to load from storage",
                    );
                    let cf = load_chain_config(tx, header_cf.commit())
                        .await
                        .context(format!(
                            "loading chain config {} for header {},{:?}",
                            header_cf.commit(),
                            header.height(),
                            proposal.view_number()
                        ))?;

                    // If we had to fetch a chain config now, store it in the catchup implementation
                    // so the STF will be able to look it up later.
                    catchup.add_chain_config(cf);
                    cf
                },
            }
        };

        accounts.insert(chain_config.fee_recipient);
        accounts.extend(
            get_l1_deposits(instance, header, parent, chain_config.fee_contract)
                .await
                .into_iter()
                .map(|fee| fee.account()),
        );
        accounts.extend(header.fee_info().accounts());
        parent = proposal;
    }
    Ok(accounts)
}

/// Identifies all reward accounts required to replay the State Transition Function
/// for the given leaf proposals. These accounts should be present in the Merkle tree
/// *before* applying the STF to avoid recursive catchup (i.e., STF triggering another catchup).
async fn reward_header_dependencies(
    instance: &NodeState,
    leaves: impl IntoIterator<Item = &Leaf2>,
) -> anyhow::Result<HashSet<RewardAccountV2>> {
    let mut reward_accounts = HashSet::default();
    let epoch_height = instance.epoch_height;

    let Some(epoch_height) = epoch_height else {
        tracing::info!("epoch height is not set. returning empty reward_header_dependencies");
        return Ok(HashSet::new());
    };

    let coordinator = instance.coordinator.clone();
    let first_epoch = coordinator.membership().first_epoch();
    // add all the chain configs needed to apply STF to headers to the catchup
    for proposal in leaves {
        let header = proposal.block_header();

        let height = header.height();
        let view = proposal.view_number();
        tracing::debug!(height, ?view, "fetching dependencies for proposal");

        let version = header.version();
        // Skip if version is less than epoch version
        if version < EPOCH_VERSION || version >= EPOCH_REWARD_VERSION {
            continue;
        }

        let proposal_epoch = EpochNumber::new(epoch_from_block_number(height, epoch_height));

        // reward distribution starts third epoch onwards
        if proposal_epoch <= first_epoch + 1 {
            continue;
        }

        let epoch_membership = match coordinator.membership_for_epoch(proposal_epoch) {
            Ok(e) => e,
            Err(err) => {
                tracing::info!(
                    "failed to get membership for epoch={proposal_epoch:?}. err={err:#}"
                );

                coordinator
                    .wait_for_catchup(proposal_epoch)
                    .await
                    .context(format!("failed to catchup for epoch={proposal_epoch}"))?
            },
        };

        let snapshot = epoch_membership.snapshot();
        let leader = snapshot.lookup_leader(proposal.view_number())?;
        let validator = snapshot.validator_config(&leader)?;

        reward_accounts.insert(RewardAccountV2(validator.account));

        let delegators: Vec<RewardAccountV2> = validator
            .delegators
            .keys()
            .map(|d| RewardAccountV2(*d))
            .collect();

        reward_accounts.extend(delegators);
    }
    Ok(reward_accounts)
}

async fn get_leaf_from_proposal<Mode, P>(
    tx: &mut Transaction<Mode>,
    where_clause: &str,
    param: P,
) -> anyhow::Result<Leaf2>
where
    P: Type<Db> + for<'q> Encode<'q, Db>,
{
    let (data,) = query_as::<(Vec<u8>,)>(&format!(
        "SELECT data FROM quorum_proposals2 WHERE {where_clause} LIMIT 1",
    ))
    .bind(param)
    .fetch_one(tx.as_mut())
    .await?;
    let proposal: Proposal<SeqTypes, QuorumProposalWrapper<SeqTypes>> =
        bincode::deserialize(&data)?;
    Ok(Leaf2::from_quorum_proposal(&proposal.data))
}

#[cfg(any(test, feature = "testing"))]
pub(crate) mod impl_testable_data_source {

    use hotshot_query_service::{
        availability::LeafQueryData,
        data_source::{
            Transaction as _,
            storage::{
                MerklizedStateHeightStorage as _, SerializableRetry as _,
                UpdateAvailabilityStorage as _, pruning::StrippedHeight,
                sql::StorageConnectionType,
            },
        },
        merklized_state::UpdateStateData,
        serializable_retry,
    };

    pub(crate) use super::super::persistence::tmp_options;
    use super::{super::qs::testing::TmpDb, *};
    use crate::api::{
        self,
        data_source::testing::{
            DeferredMigration, TestableSequencerDataSource, TestableSqlDataSource,
        },
    };

    #[async_trait]
    impl TestableSequencerDataSource for DataSource {
        type Storage = TmpDb;

        async fn create_storage() -> Self::Storage {
            TmpDb::init().await
        }

        fn persistence_options(storage: &Self::Storage) -> Self::Options {
            Options::try_from(tmp_options(storage)).unwrap()
        }

        fn leaf_only_ds_options(
            storage: &Self::Storage,
            opt: api::Options,
        ) -> anyhow::Result<api::Options> {
            let mut ds_opts = tmp_options(storage);
            ds_opts.lightweight = true;
            Ok(opt.query_sql(Default::default(), ds_opts))
        }

        fn options(storage: &Self::Storage, opt: api::Options) -> api::Options {
            opt.query_sql(Query::default(), tmp_options(storage))
        }
    }

    #[async_trait]
    impl TestableSqlDataSource for DataSource {
        type SqlStorage = SqlStorage;

        fn tmp_options(storage: &Self::Storage) -> SqlOptions {
            tmp_options(storage)
        }

        fn sql_persistence_options(opt: SqlOptions) -> Self::Options {
            Options::try_from(opt).unwrap()
        }

        async fn on_request_data_source(
            storage: &Self::Storage,
            provider: Provider,
        ) -> anyhow::Result<Self> {
            Config::try_from(&tmp_options(storage))?
                .builder(provider)
                .await?
                .disable_proactive_fetching()
                .disable_aggregator()
                .build()
                .await
        }

        async fn prune_state_below(ds: &Self, height: u64, cfg: &PrunerCfg) -> anyhow::Result<()> {
            let sql: &SqlStorage = ds.as_ref();
            sql.prune_state_below(height, 0, cfg).await
        }

        async fn connect(
            opt: &SqlOptions,
            connection_type: StorageConnectionType,
        ) -> anyhow::Result<SqlStorage> {
            Ok(SqlStorage::connect(Config::try_from(opt)?, connection_type).await?)
        }

        async fn local_block_height(db: &SqlStorage) -> anyhow::Result<u64> {
            let mut tx = db.read().await?;
            Ok(NodeStorage::<SeqTypes>::block_height(&mut tx).await? as u64)
        }

        // Read in this order because every move of the pruned height, up by a batch or down by
        // the startup repair, lands below the head, and the head only grows, so a head read
        // after the pruned height is always above it.
        async fn state_heights(db: &SqlStorage) -> anyhow::Result<(Option<u64>, u64)> {
            let mut tx = db.read().await?;
            let pruned = tx.load_state_pruned_height().await?;
            let head = tx.get_last_state_height().await? as u64;
            Ok((pruned, head))
        }

        async fn state_start_height(db: &SqlStorage) -> anyhow::Result<Option<u64>> {
            Ok(db.read().await?.load_state_start_height().await?)
        }

        async fn lowest_block_tree_node(db: &SqlStorage) -> anyhow::Result<u64> {
            let mut tx = db.read().await?;
            let lowest: Option<i64> =
                sqlx::query_scalar("SELECT min(created) FROM block_merkle_tree")
                    .fetch_one(tx.as_mut())
                    .await?;
            lowest
                .map(|height| height as u64)
                .context("no block tree nodes")
        }

        async fn insert_leaf(
            db: &SqlStorage,
            leaf: &LeafQueryData<SeqTypes>,
        ) -> anyhow::Result<()> {
            let mut tx = db.write().await?;
            tx.insert_leaf(leaf).await?;
            tx.commit().await
        }

        async fn set_last_state_height(db: &SqlStorage, height: u64) -> anyhow::Result<()> {
            let mut tx = db.write().await?;
            UpdateStateData::<SeqTypes, BlockMerkleTree, { BlockMerkleTree::ARITY }>::set_last_state_height(
                &mut tx,
                height as usize,
            )
            .await?;
            tx.commit().await
        }

        async fn stamp_state_pruned_height(db: &SqlStorage, height: u64) -> anyhow::Result<()> {
            let mut tx = db.write().await?;
            tx.upsert(
                "pruned_height",
                ["id", "last_height"],
                ["id"],
                [(Transaction::<Write>::STATE_PRUNED_HEIGHT_ID, height as i64)],
            )
            .await?;
            tx.commit().await
        }

        async fn set_stripped_height(
            db: &SqlStorage,
            stripped: StrippedHeight,
        ) -> anyhow::Result<()> {
            let mut tx = db.write().await?;
            tx.upsert(
                "stripped_height",
                ["id", "first_height", "last_height", "epoch_height"],
                ["id"],
                [(
                    1,
                    stripped.first_height as i64,
                    stripped.height as i64,
                    stripped.epoch_height as i64,
                )],
            )
            .await?;
            tx.commit().await
        }

        async fn strip_signatures(db: &SqlStorage, epoch_height: u64) -> anyhow::Result<()> {
            let cfg = StripCfg {
                epoch_height,
                retained_epochs: 0,
            };
            let unproven = db.strip_signatures::<SeqTypes>(&cfg).await?;
            ensure!(unproven.is_none(), "signatures are kept: {unproven:?}");
            Ok(())
        }

        // The node may be writing new blocks meanwhile, so a serialization conflict is retried.
        async fn prune_data_to(db: &SqlStorage, pruned: u64) -> anyhow::Result<()> {
            serializable_retry!(db, || async {
                let mut tx = db.write().await?;
                tx.upsert(
                    "pruned_height",
                    ["id", "last_height"],
                    ["id"],
                    [(Transaction::<Write>::PRUNED_HEIGHT_ID, pruned as i64)],
                )
                .await?;
                for statement in [
                    "DELETE FROM transactions WHERE block_height <= $1",
                    "DELETE FROM leaf2 WHERE height <= $1",
                    "DELETE FROM header WHERE height <= $1",
                ] {
                    sqlx::query(statement)
                        .bind(pruned as i64)
                        .execute(tx.as_mut())
                        .await?;
                }
                tx.commit().await
            })
            .await
        }

        async fn delete_data_between(db: &SqlStorage, from: u64, to: u64) -> anyhow::Result<()> {
            let mut tx = db.write().await?;
            for statement in [
                "DELETE FROM transactions WHERE block_height > $1 AND block_height <= $2",
                "DELETE FROM leaf2 WHERE height > $1 AND height <= $2",
                "DELETE FROM header WHERE height > $1 AND height <= $2",
            ] {
                sqlx::query(statement)
                    .bind(from as i64)
                    .bind(to as i64)
                    .execute(tx.as_mut())
                    .await?;
            }
            tx.commit().await
        }

        async fn count_leaves_up_to(db: &SqlStorage, height: u64) -> anyhow::Result<i64> {
            let mut tx = db.read().await?;
            Ok(
                sqlx::query_scalar("SELECT count(*) FROM leaf2 WHERE height <= $1")
                    .bind(height as i64)
                    .fetch_one(tx.as_mut())
                    .await?,
            )
        }

        async fn data_heights(db: &SqlStorage) -> anyhow::Result<(Option<u64>, Option<u64>)> {
            let mut tx = db.read().await?;
            let pruned = tx.load_pruned_height().await?;
            let lowest: Option<i64> =
                sqlx::query_scalar("SELECT min(height) FROM leaf2 WHERE height > 0")
                    .fetch_one(tx.as_mut())
                    .await?;
            Ok((pruned, lowest.map(|height| height as u64)))
        }

        async fn insert_deferred_migration(
            db: &SqlStorage,
            migration: DeferredMigration,
        ) -> anyhow::Result<()> {
            let DeferredMigration {
                name,
                started_at,
                completed_at,
                last_offset,
            } = migration;
            let mut tx = db.write().await?;
            sqlx::query(
                "INSERT INTO deferred_migrations (name, started_at, completed_at, last_offset)
                 VALUES ($1, $2, $3, $4)",
            )
            .bind(name)
            .bind(started_at)
            .bind(completed_at)
            .bind(last_offset)
            .execute(tx.as_mut())
            .await?;
            tx.commit().await
        }

        async fn reconstruct_state(
            db: &SqlStorage,
            instance: &NodeState,
            from_height: u64,
            to_view: ViewNumber,
            fee_accounts: &[FeeAccount],
            reward_accounts: &[RewardAccountV2],
        ) -> anyhow::Result<(ValidatedState, Leaf2)> {
            let mut tx = db.read().await?;
            reconstruct_state(
                instance,
                db,
                &mut tx,
                from_height,
                to_view,
                fee_accounts,
                reward_accounts,
            )
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        future::{pending, ready},
        marker::PhantomData,
        num::NonZeroU64,
        sync::Arc,
        time::Duration,
    };

    use alloy::primitives::{Address, U256};
    use axum::{
        Json, Router,
        extract::Path,
        http::{HeaderMap, Uri},
        response::Redirect,
        routing::get,
    };
    use committable::{Commitment, Committable};
    use espresso_api::error::AvailabilityError;
    use espresso_types::{
        BLOCK_MERKLE_TREE_HEIGHT, BackoffParams, BlockMerkleTree, EpochCommittees,
        FEE_MERKLE_TREE_HEIGHT, FeeAccount, FeeAmount, FeeMerkleTree, Leaf2, NodeState, PubKey,
        TEST_UPGRADE,
        v0::traits::StateCatchup,
        v0_3::Fetcher,
        v0_4::{REWARD_MERKLE_TREE_V2_HEIGHT, RewardMerkleTreeV2},
    };
    use hotshot_example_types::storage_types::TestStorage;
    use hotshot_metrics::NoMetrics;
    use hotshot_query_service::{
        QueryError,
        availability::{LeafId, LeafQueryData},
        data_source::{
            Transaction, VersionedDataSource,
            storage::{
                AvailabilityStorage, SerializableRetry, UpdateAvailabilityStorage,
                pruning::{PrunedHeightDataSource, PrunedHeightStorage, StrippedHeight},
                sql::StorageConnectionType,
            },
        },
        fetching::provider::TrustedQueryServiceProvider,
        merklized_state::{MerklizedState, UpdateStateData},
        node::NodeDataSource,
        serializable_retry,
        types::HeightIndexed,
    };
    use hotshot_types::{
        PeerConfig, ValidatorConfig,
        consensus_signature::{ConsensusPrivKey, ConsensusQc},
        data::{
            EpochNumber, ViewChangeEvidence2, ViewNumber, digest_form::HasDigestForm,
            strip::StripSignatures,
        },
        epoch_membership::EpochMembershipCoordinator,
        message::UpgradeLock,
        simple_certificate::{
            LatestTimeoutSignatures, QuorumCertificate2, TimeoutCertificate3, UpgradeCertificate,
        },
        simple_vote::{QuorumData2, UpgradeProposalData, VersionedVoteData, Vote2Data},
        slh_dsa::{
            CertificateParams, ConsensusParameterSet, ParameterSet, SlhDsaPrivKey, SlhDsaPubKey,
            SlhDsaQc,
        },
        stake_table::StakeTableEntry,
        traits::signature_key::{SchemeId, SignatureKey},
        vote::Certificate as _,
    };
    use http_client::{Client, StatusCode, Url, error::ClientErr};
    use http_wire::{ServerError, respond};
    use jf_merkle_tree_compat::{
        AppendableMerkleTreeScheme, ForgetableMerkleTreeScheme, LookupResult, MerkleTreeScheme,
        ToTraversalPath, UniversalMerkleTreeScheme,
    };
    use light_client::{
        client::{Client as _, QueryServiceClient},
        state::LightClient,
        storage::LightClientSqliteOptions,
        testing::{TestClient, custom_leaf_chain, leaf_chain, leaf_chain_with_upgrade},
    };
    use test_utils::reserve_tcp_port;
    use tokio::{
        net::TcpListener,
        spawn,
        time::{sleep, timeout},
    };
    use vbs::version::Version;
    use versions::{
        DRB_AND_HEADER_UPGRADE_VERSION, EPOCH_REWARD_VERSION, EPOCH_VERSION, NEW_PROTOCOL_VERSION,
        SLH_DSA_VERSION, Upgrade,
    };

    use super::{
        super::qs::{
            Config, SqlStorage, StripCfg, Transaction as SqlTransaction, Write, testing::TmpDb,
        },
        ArchiveStateGc, DataSource, LEAF_CHAIN_RESPONSE_BYTES, LEAF_READ_WINDOW, Options, SeqTypes,
        SignatureStripper, SqlOptions,
        impl_testable_data_source::tmp_options,
        leaf_chain_within, query_as,
    };
    use crate::{
        SequencerApiVersion,
        api::{
            self, ApiState, RewardMerkleTreeDataSource, StorageState,
            data_source::{
                Provider, SequencerDataSource,
                testing::{TestableSequencerDataSource, TestableSqlDataSource},
            },
            light_client::test::store_leaves_and_state,
            state::NodeApiStateImpl,
            test_helpers::{TestNetwork, TestNetworkConfigBuilder},
        },
        catchup::{CatchupStorage, SqlStateCatchup, StatePeers},
        testing::TestConfigBuilder,
    };

    async fn write_fee_state(storage: &SqlStorage, account: FeeAccount, balance: u64, height: u64) {
        let mut tree = FeeMerkleTree::new(FEE_MERKLE_TREE_HEIGHT);
        tree.update(account, FeeAmount::from(balance)).unwrap();
        let proof = match tree.universal_lookup(account) {
            LookupResult::Ok(_, proof) => proof,
            _ => panic!("account not in tree"),
        };
        let path = <FeeAccount as ToTraversalPath<{ FeeMerkleTree::ARITY }>>::to_traversal_path(
            &account,
            tree.height(),
        );

        let mut tx = storage.write().await.unwrap();
        UpdateStateData::<SeqTypes, FeeMerkleTree, { FeeMerkleTree::ARITY }>::insert_merkle_nodes(
            &mut tx, proof, path, height,
        )
        .await
        .unwrap();
        UpdateStateData::<SeqTypes, FeeMerkleTree, { FeeMerkleTree::ARITY }>::set_last_state_height(
            &mut tx,
            height as usize,
        )
        .await
        .unwrap();
        Transaction::commit(tx).await.unwrap();
    }

    async fn fee_state_heights(storage: &SqlStorage) -> Vec<u64> {
        let mut tx = storage.read().await.unwrap();
        query_as::<(i64,)>(&format!(
            "SELECT DISTINCT created FROM {} ORDER BY created",
            FeeMerkleTree::state_type()
        ))
        .fetch_all(tx.as_mut())
        .await
        .unwrap()
        .into_iter()
        .map(|(height,)| height as u64)
        .collect()
    }

    /// The collector's options reach storage: the fee tree is a state table and the floor applies.
    #[tokio::test]
    #[test_log::test]
    async fn test_archive_state_gc_prunes_fee_state() {
        let db = TmpDb::init().await;
        let mut opt = tmp_options(&db);
        opt.archive_state_min_retention = 2;
        let storage = SqlStorage::connect(
            Config::try_from(&opt).unwrap(),
            StorageConnectionType::Query,
        )
        .await
        .unwrap();

        let account = FeeAccount::from(Address::repeat_byte(0x42));
        for height in 1..=5 {
            write_fee_state(&storage, account, 100 * height, height).await;
        }

        // Light client history at 4, floor 2 under head 5: target 3, marker 2.
        let gc = ArchiveStateGc::new(&opt);
        storage
            .prune_state_below(4, gc.min_retention, &gc.cfg)
            .await
            .unwrap();
        assert_eq!(fee_state_heights(&storage).await, [2, 3, 4, 5]);
        let mut tx = storage.read().await.unwrap();
        assert_eq!(tx.load_state_pruned_height().await.unwrap(), Some(2));
        assert_eq!(tx.load_pruned_height().await.unwrap(), None);
    }

    /// The data pruner deletes the leaf and header at the state head and keeps the ones above it,
    /// while the state pruner keeps the head's snapshot. The local catchup still reads that
    /// snapshot, by the root it is given.
    #[tokio::test]
    #[test_log::test]
    async fn test_catchup_reads_snapshot_without_header() {
        let db = TmpDb::init().await;
        let storage = Arc::new(
            SqlStorage::connect(
                Config::try_from(&tmp_options(&db)).unwrap(),
                StorageConnectionType::Query,
            )
            .await
            .unwrap(),
        );

        // A head snapshot whose leaf and header the data pruner deleted, below a stored leaf.
        let height = 3;
        let leaves = leaf_chain(0..=height + 1, DRB_AND_HEADER_UPGRADE_VERSION).await;
        let mut tx = storage.write().await.unwrap();
        tx.insert_leaf(&leaves[height as usize + 1]).await.unwrap();
        Transaction::commit(tx).await.unwrap();

        let account = FeeAccount::from(Address::repeat_byte(0x42));
        let absent = FeeAccount::from(Address::repeat_byte(0x43));
        write_fee_state(&storage, account, 100, height).await;
        let mut fee_tree = FeeMerkleTree::new(FEE_MERKLE_TREE_HEIGHT);
        fee_tree.update(account, FeeAmount::from(100)).unwrap();
        let fee_root = fee_tree.commitment();

        let mut block_tree = BlockMerkleTree::new(BLOCK_MERKLE_TREE_HEIGHT);
        for leaf in &leaves[..height as usize] {
            block_tree.push(leaf.block_hash()).unwrap();
        }
        let frontier = block_tree.lookup(height - 1).expect_ok().unwrap().1;
        let mut tx = storage.write().await.unwrap();
        UpdateStateData::<SeqTypes, BlockMerkleTree, { BlockMerkleTree::ARITY }>::insert_merkle_nodes(
            &mut tx,
            frontier,
            ToTraversalPath::<{ BlockMerkleTree::ARITY }>::to_traversal_path(
                &(height - 1),
                BLOCK_MERKLE_TREE_HEIGHT,
            ),
            height,
        )
        .await
        .unwrap();
        Transaction::commit(tx).await.unwrap();

        let instance = NodeState::mock();
        let view = ViewNumber::new(height);

        // The reads through the leaf and header fail, so the catchup has to read by root.
        let err = storage
            .get_accounts(&instance, height, view, &[account])
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains(&format!("leaf {height} not available")),
            "{err:#}"
        );
        storage
            .get_frontier(&instance, height, view)
            .await
            .unwrap_err();

        let catchup = SqlStateCatchup::new(storage, BackoffParams::disabled());

        let proofs = catchup
            .try_fetch_accounts(0, &instance, height, view, fee_root, &[account, absent])
            .await
            .unwrap();
        let balances = proofs
            .iter()
            .map(|proof| proof.verify(&fee_root).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(balances, [U256::from(100), U256::ZERO]);

        let mut block_tree_from_root = BlockMerkleTree::from_commitment(block_tree.commitment());
        catchup
            .try_remember_blocks_merkle_tree(0, &instance, height, view, &mut block_tree_from_root)
            .await
            .unwrap();
        assert!(block_tree_from_root.lookup(height - 1).expect_ok().is_ok());

        // A root the snapshot does not have is rejected, not trusted.
        let wrong_root = FeeMerkleTree::new(FEE_MERKLE_TREE_HEIGHT).commitment();
        catchup
            .try_fetch_accounts(0, &instance, height, view, wrong_root, &[account])
            .await
            .unwrap_err();
    }

    async fn insert_test_header(
        tx: &mut SqlTransaction<Write>,
        block_height: u64,
        reward_tree: &RewardMerkleTreeV2,
    ) {
        let reward_commitment = serde_json::to_value(reward_tree.commitment()).unwrap();
        let test_data = serde_json::json!({
            "block_merkle_tree_root": format!("block_root_{}", block_height),
            "fee_merkle_tree_root": format!("fee_root_{}", block_height),
            "fields": {
                RewardMerkleTreeV2::header_state_commitment_field(): reward_commitment
            }
        });
        tx.upsert(
            "header",
            [
                "height",
                "hash",
                "payload_hash",
                "timestamp",
                "data",
                "ns_table",
            ],
            ["height"],
            [(
                block_height as i64,
                format!("hash_{}", block_height),
                format!("payload_{}", block_height),
                block_height as i64,
                test_data,
                "ns_table".to_string(),
            )],
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_merkle_proof_gc() {
        let db = TmpDb::init().await;
        let opt = tmp_options(&db);
        let cfg = Config::try_from(&opt).expect("failed to create config from options");
        let storage = SqlStorage::connect(cfg, StorageConnectionType::Query)
            .await
            .expect("failed to connect to storage");

        let account = vec![0; 32];

        // Insert mock leaves at heights 0-2 so load_proof can check leaf version.
        let leaves = leaf_chain(0..=2, DRB_AND_HEADER_UPGRADE_VERSION).await;
        let mut tx = storage.write().await.unwrap();
        for leaf in &leaves {
            tx.insert_leaf(leaf).await.unwrap();
        }
        Transaction::commit(tx).await.unwrap();

        // Insert some mock proofs at heights 0-2.
        for h in 0..=2 {
            storage
                .persist_proofs(h, [(account.clone(), h.to_le_bytes().to_vec())].into_iter())
                .await
                .unwrap();
        }

        // Test garbage collection.
        storage.garbage_collect(2).await.unwrap();

        // Make sure the proof at height 2 is still available.
        assert_eq!(
            storage.load_proof(2, account.clone(), 0).await.unwrap(),
            2u64.to_le_bytes()
        );

        // Meanwhile, the proofs at heights 0-1 have been garbage collected.
        for h in 0..2 {
            let err = storage.load_proof(h, account.clone(), 0).await.unwrap_err();
            assert!(err.to_string().contains("Missing proof"), "{err:#}");
        }

        // Garbage collect the remaining proof.
        storage.garbage_collect(3).await.unwrap();
        let err = storage.load_proof(2, account, 0).await.unwrap_err();
        assert!(err.to_string().contains("Missing proof"), "{err:#}");
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_load_proof_v5_epoch_boundary() {
        let db = TmpDb::init().await;
        let opt = tmp_options(&db);
        let cfg = Config::try_from(&opt).expect("failed to create config from options");
        let storage = SqlStorage::connect(cfg, StorageConnectionType::Query)
            .await
            .expect("failed to connect to storage");

        let epoch_height = 10u64;
        let account = vec![0; 32];

        // Create V5 leaves at heights 0..=15.
        let leaves = leaf_chain(0..=15, EPOCH_REWARD_VERSION).await;
        let mut tx = storage.write().await.unwrap();
        for leaf in &leaves {
            tx.insert_leaf(leaf).await.unwrap();
        }
        Transaction::commit(tx).await.unwrap();

        // Store proofs only at epoch boundaries (height 10).
        let boundary_proof = b"proof_at_10".to_vec();
        {
            let mut tx = storage.write().await.unwrap();
            tx.upsert(
                "reward_merkle_tree_v2_proofs",
                ["height", "account", "proof"],
                ["height", "account"],
                [(10i64, account.clone(), boundary_proof.clone())],
            )
            .await
            .unwrap();
            Transaction::commit(tx).await.unwrap();
        }

        // Querying at the epoch boundary itself should return the proof directly.
        assert_eq!(
            storage
                .load_proof(10, account.clone(), epoch_height)
                .await
                .unwrap(),
            boundary_proof,
        );

        // Querying at a non-boundary V5 height (e.g. 15) should resolve to the
        // previous epoch boundary (10) and return its proof.
        assert_eq!(
            storage
                .load_proof(15, account.clone(), epoch_height)
                .await
                .unwrap(),
            boundary_proof,
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_load_proof_v4_to_v5_upgrade_boundary() {
        let db = TmpDb::init().await;
        let opt = tmp_options(&db);
        let cfg = Config::try_from(&opt).expect("failed to create config from options");
        let storage = SqlStorage::connect(cfg, StorageConnectionType::Query)
            .await
            .expect("failed to connect to storage");

        let epoch_height = 10u64;
        let account = vec![0; 32];

        // V4 leaves at heights 0..=10, V5 from height 11 onward.
        // The upgrade happens at height 11.
        let upgrade = Upgrade::new(DRB_AND_HEADER_UPGRADE_VERSION, EPOCH_REWARD_VERSION);
        let leaves = leaf_chain_with_upgrade(0..=15, 11, upgrade).await;
        {
            let mut tx = storage.write().await.unwrap();
            for leaf in &leaves {
                tx.insert_leaf(leaf).await.unwrap();
            }
            Transaction::commit(tx).await.unwrap();
        }

        // Querying at V5 height 15 resolves to prev epoch boundary
        // But leaf at height 10 is V4, so this should fail.
        storage
            .load_proof(15, account.clone(), epoch_height)
            .await
            .unwrap_err();

        let v4_proof = b"v4_proof_at_5".to_vec();
        {
            let mut tx = storage.write().await.unwrap();
            tx.upsert(
                "reward_merkle_tree_v2_proofs",
                ["height", "account", "proof"],
                ["height", "account"],
                [(5i64, account.clone(), v4_proof.clone())],
            )
            .await
            .unwrap();
            Transaction::commit(tx).await.unwrap();
        }
        assert_eq!(
            storage.load_proof(5, account.clone(), 0).await.unwrap(),
            v4_proof,
        );
    }

    /// When the L1-finalized height lies inside an epoch, `persist_reward_proofs` stores proofs
    /// from the reward tree at the newest epoch boundary below it, at that boundary: not from or at
    /// the boundary one epoch lower, and not at the finalized height. In tests the finalized height
    /// is the height passed in.
    #[tokio::test]
    #[test_log::test]
    async fn test_persist_reward_proofs_inside_epoch_uses_boundary_below() {
        use espresso_types::v0_3::RewardAmount;
        use tokio::time::{Duration, Instant, sleep};

        use super::{RewardAccountQueryDataV2, RewardAccountV2};

        let db = TmpDb::init().await;
        let opt = tmp_options(&db);
        let cfg = Config::try_from(&opt).expect("failed to create config from options");
        let storage = SqlStorage::connect(cfg, StorageConnectionType::Query)
            .await
            .expect("failed to connect to storage");

        let epoch_height = 10u64;
        let boundary = 2 * epoch_height;
        let lower_boundary = boundary - epoch_height;
        let finalized = boundary + 5;
        let account = RewardAccountV2(Address::repeat_byte(1));

        let leaves = leaf_chain(0..=finalized, EPOCH_REWARD_VERSION).await;
        let mut tx = storage.write().await.unwrap();
        for leaf in &leaves {
            tx.insert_leaf(leaf).await.unwrap();
        }
        Transaction::commit(tx).await.unwrap();

        // The account's balance differs between the two trees, so a proof shows its tree.
        for (height, balance) in [(lower_boundary, 1u64), (boundary, 2)] {
            let mut tree = RewardMerkleTreeV2::new(REWARD_MERKLE_TREE_V2_HEIGHT);
            tree.update(account, RewardAmount(U256::from(balance)))
                .unwrap();
            storage.save_reward_tree_v2(height, &tree).await.unwrap();
        }
        assert!(
            !storage.proof_exists(boundary).await,
            "setup: no proofs at {boundary} yet"
        );

        let node_state = NodeState::mock().with_epoch_height(epoch_height);
        storage
            .persist_reward_proofs(&node_state, finalized, EPOCH_REWARD_VERSION)
            .await
            .unwrap();

        // A spawned task writes the proofs, so they can land after the call returns.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !storage.proof_exists(boundary).await {
            assert!(
                Instant::now() < deadline,
                "no proofs at the boundary {boundary} below the finalized height {finalized}"
            );
            sleep(Duration::from_millis(100)).await;
        }
        let proof = storage
            .load_proof(
                boundary,
                bincode::serialize(&account).unwrap(),
                epoch_height,
            )
            .await
            .unwrap();
        let proof: RewardAccountQueryDataV2 = bincode::deserialize(&proof).unwrap();
        assert_eq!(
            proof.balance,
            U256::from(2),
            "the proofs at {boundary} come from the tree at {boundary}"
        );
        for height in [lower_boundary, finalized] {
            assert!(
                !storage.proof_exists(height).await,
                "proofs stored at {height}, finalized height {finalized}"
            );
        }
    }

    /// On a fresh pruned node, `load_proof` at a pruned height inside an epoch returns the proof
    /// stored at the newest boundary below it, though neither leaf is in storage. Reward claimants
    /// ask at the L1-finalized height, which can be below the node's first block.
    #[tokio::test]
    #[test_log::test]
    async fn test_load_proof_pruned_height_inside_epoch() {
        let db = TmpDb::init().await;
        let epoch_height = 10;
        let account = vec![0; 32];
        // Pruned height 35.
        let storage = fresh_pruned_storage(&db, 36..=40, &account, &[10, 20, 30, 40]).await;

        for (height, boundary) in [(25, 20), (35, 30)] {
            assert_eq!(
                load_proof_text(&storage, height, &account, epoch_height).await,
                stored_proof(boundary),
                "pruned height {height}"
            );
        }
    }

    /// On a fresh pruned node, `load_proof` at a pruned height that ends an epoch returns the proof
    /// stored at that height, not at the boundary below it.
    #[tokio::test]
    #[test_log::test]
    async fn test_load_proof_pruned_height_at_boundary() {
        let db = TmpDb::init().await;
        let epoch_height = 10;
        let account = vec![0; 32];
        // Pruned height 30, itself a boundary.
        let storage = fresh_pruned_storage(&db, 31..=40, &account, &[10, 20, 30, 40]).await;

        for height in [20, 30] {
            assert_eq!(
                load_proof_text(&storage, height, &account, epoch_height).await,
                stored_proof(height),
                "pruned boundary {height}"
            );
        }
    }

    /// `load_proof` at a stored V0.5 height inside an epoch returns the proof at the boundary below
    /// it when the leaf at that boundary is pruned: the boundary is the pruned height, or below it.
    #[tokio::test]
    #[test_log::test]
    async fn test_load_proof_boundary_leaf_pruned() {
        let epoch_height = 10;
        let account = vec![0; 32];

        for first_block in [31, 36] {
            let db = TmpDb::init().await;
            let storage =
                fresh_pruned_storage(&db, first_block..=40, &account, &[20, 30, 40]).await;

            for height in [first_block, 39] {
                assert_eq!(
                    load_proof_text(&storage, height, &account, epoch_height).await,
                    stored_proof(30),
                    "first block {first_block}, height {height}"
                );
            }
        }
    }

    /// Guard: on a pruned node, a height above the pruned height whose leaf is not stored yet
    /// (a future height) is an error, though its boundary has a proof. Only pruned heights may
    /// fall back to their boundary, not every height whose leaf is missing.
    #[tokio::test]
    #[test_log::test]
    async fn test_load_proof_future_height_on_pruned_db_fails() {
        let db = TmpDb::init().await;
        let epoch_height = 10;
        let account = vec![0; 32];
        // Pruned height 35.
        let storage = fresh_pruned_storage(&db, 36..=40, &account, &[10, 20, 30, 40]).await;

        let result = try_load_proof_text(&storage, 45, &account, epoch_height).await;
        assert!(result.is_err(), "future height 45: {result:?}");
    }

    /// Guard: a pruned height in the first epoch is an error, as no proofs are stored for the first
    /// epoch: its boundary would be genesis. The proof row at 0 makes a fallback to genesis visible.
    #[tokio::test]
    #[test_log::test]
    async fn test_load_proof_pruned_first_epoch_fails() {
        let epoch_height = 10;
        let account = vec![0; 32];

        // Pruned height 7, in the first epoch, and 35, above it.
        for first_block in [8, 36] {
            let db = TmpDb::init().await;
            let storage =
                fresh_pruned_storage(&db, first_block..=40, &account, &[0, 10, 20, 30, 40]).await;

            let result = try_load_proof_text(&storage, 5, &account, epoch_height).await;
            assert!(
                result.is_err(),
                "first block {first_block}, height 5: {result:?}"
            );
        }
    }

    /// Guard: a pruned height whose boundary has no stored proof is an error. It must not fall back
    /// to a proof at another boundary, which holds other balances.
    #[tokio::test]
    #[test_log::test]
    async fn test_load_proof_pruned_height_without_boundary_proof_fails() {
        let db = TmpDb::init().await;
        let epoch_height = 10;
        let account = vec![0; 32];
        // Pruned height 35, no proof at 20.
        let storage = fresh_pruned_storage(&db, 36..=40, &account, &[10, 30, 40]).await;

        let result = try_load_proof_text(&storage, 25, &account, epoch_height).await;
        assert!(result.is_err(), "pruned height 25: {result:?}");
    }

    /// A fresh pruned database whose first block is the start of `leaves`, as a pruned node has
    /// it after it stores its first decided block: the heights below the first block count as
    /// pruned, and the V0.5 `leaves` are stored. It also stores a proof for `account` at each of
    /// `boundaries`, each with its own contents (see `stored_proof`).
    async fn fresh_pruned_storage(
        db: &TmpDb,
        leaves: std::ops::RangeInclusive<u64>,
        account: &[u8],
        boundaries: &[u64],
    ) -> SqlStorage {
        use hotshot_query_service::data_source::storage::pruning::PruneStorage;

        let mut opt = tmp_options(db);
        opt.prune = true;
        let storage = SqlStorage::connect(
            Config::try_from(&opt).unwrap(),
            StorageConnectionType::Query,
        )
        .await
        .unwrap();

        let first_block = *leaves.start();
        storage.init_pruned_height(first_block).await.unwrap();
        let mut tx = storage.write().await.unwrap();
        for leaf in leaf_chain(leaves, EPOCH_REWARD_VERSION).await {
            tx.insert_leaf(&leaf).await.unwrap();
        }
        for &boundary in boundaries {
            tx.upsert(
                "reward_merkle_tree_v2_proofs",
                ["height", "account", "proof"],
                ["height", "account"],
                [(
                    boundary as i64,
                    account.to_vec(),
                    stored_proof(boundary).into_bytes(),
                )],
            )
            .await
            .unwrap();
        }
        Transaction::commit(tx).await.unwrap();

        let mut tx = storage.read().await.unwrap();
        assert_eq!(
            tx.load_pruned_height().await.unwrap(),
            Some(first_block - 1),
            "setup: the heights below the first block {first_block} count as pruned"
        );
        storage
    }

    /// The contents of the proof `fresh_pruned_storage` stores at `boundary`.
    fn stored_proof(boundary: u64) -> String {
        format!("proof at {boundary}")
    }

    /// The proof `load_proof` returns, as text. Panics with the error chain on an error.
    async fn load_proof_text(
        storage: &SqlStorage,
        height: u64,
        account: &[u8],
        epoch_height: u64,
    ) -> String {
        let proof = storage
            .load_proof(height, account.to_vec(), epoch_height)
            .await
            .unwrap_or_else(|err| panic!("load_proof({height}): {err:#}"));
        String::from_utf8(proof).unwrap()
    }

    /// The result of `load_proof`, with a returned proof as text.
    async fn try_load_proof_text(
        storage: &SqlStorage,
        height: u64,
        account: &[u8],
        epoch_height: u64,
    ) -> anyhow::Result<String> {
        let proof = storage
            .load_proof(height, account.to_vec(), epoch_height)
            .await?;
        Ok(String::from_utf8(proof)?)
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_get_table_sizes() {
        use crate::api::data_source::DatabaseMetadataSource;

        let db = TmpDb::init().await;
        let opt = tmp_options(&db);
        let cfg = Config::try_from(&opt).expect("failed to create config from options");
        let storage = SqlStorage::connect(cfg, StorageConnectionType::Query)
            .await
            .expect("failed to connect to storage");

        // Insert some test data to ensure tables have rows
        let mut tx = storage.write().await.unwrap();

        // Insert a test header
        let reward_tree = RewardMerkleTreeV2::new(REWARD_MERKLE_TREE_V2_HEIGHT);
        insert_test_header(&mut tx, 1, &reward_tree).await;

        tx.commit().await.unwrap();

        // Call get_table_sizes and verify it doesn't error
        let table_sizes = storage
            .get_table_sizes()
            .await
            .expect("get_table_sizes should succeed");

        // Verify we got some tables back
        assert!(
            !table_sizes.is_empty(),
            "should have at least one table in the database"
        );
    }

    /// A pruned node runs without an aggregator, so it has no transaction or payload totals.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_pruned_node_has_no_totals() {
        for prune in [false, true] {
            let storage = TmpDb::init().await;
            let mut opt = tmp_options(&storage);
            opt.prune = prune;
            let ds = super::DataSource::create(
                opt.try_into().unwrap(),
                super::Provider::default(),
                false,
            )
            .await
            .unwrap();

            let res = NodeDataSource::count_transactions_in_range(&ds, .., None).await;
            if prune {
                assert!(matches!(res, Err(QueryError::NotFound)), "{res:?}");
            } else {
                assert_eq!(res.unwrap(), 0);
            }
        }
    }

    /// A node started with `--prune` deletes the totals an earlier run left.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_pruned_node_deletes_old_totals() {
        use std::time::Duration;

        use tokio::time::{sleep, timeout};

        let node = start_node_on_old_totals(true).await;
        timeout(Duration::from_secs(60), async {
            while !aggregate_rows(&node.storage).await.is_empty() {
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("the pruned node did not delete the old totals");
    }

    /// A node without `--prune` keeps the totals an earlier run left, as its aggregator resumes
    /// from them.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_unpruned_node_keeps_old_totals() {
        use std::time::Duration;

        use http_client::{Client, error::ClientErr};
        use tokio::time::{sleep, timeout};
        use vbs::version::StaticVersion;

        let node = start_node_on_old_totals(false).await;
        let client: Client<ClientErr, StaticVersion<0, 1>> =
            Client::new(format!("http://localhost:{}", node.port).parse().unwrap());
        assert!(client.connect(Some(Duration::from_secs(60))).await);
        timeout(Duration::from_secs(120), async {
            while client
                .get::<u64>("status/block-height")
                .send()
                .await
                .unwrap()
                < 2
            {
                sleep(Duration::from_secs(1)).await;
            }
        })
        .await
        .expect("network did not reach block height 2");

        // The aggregator may have added totals above the old ones.
        let old = aggregate_rows(&node.storage)
            .await
            .into_iter()
            .filter(|&(height, ..)| height < OLD_TOTALS_HEIGHTS)
            .collect::<Vec<_>>();
        assert_eq!(old, old_totals());
    }

    /// [`old_totals`] has totals at heights 0 to `OLD_TOTALS_HEIGHTS - 1`.
    const OLD_TOTALS_HEIGHTS: i64 = 5;

    /// The totals an earlier run left, as (height, namespace, transactions, bytes): namespace -1
    /// for all namespaces together, and namespace 7 from height 2 on. The test network has far
    /// fewer transactions, so an aggregator that counted again from genesis would not write
    /// these rows back.
    fn old_totals() -> Vec<(i64, i64, i64, i64)> {
        (0..OLD_TOTALS_HEIGHTS)
            .flat_map(|height| {
                let namespaces = if height < 2 { vec![-1] } else { vec![-1, 7] };
                namespaces
                    .into_iter()
                    .map(move |ns| (height, ns, 1000 * (height + 1), 100_000 * (height + 1)))
            })
            .collect()
    }

    /// Node 0 of a test network, serving the query API on a database it found [`old_totals`] in.
    struct OldTotalsNode {
        // Declared first, so that the network stops before the database goes.
        _network: crate::api::test_helpers::TestNetwork<crate::persistence::no_storage::Options, 5>,
        storage: SqlStorage,
        port: u16,
        _db: TmpDb,
    }

    /// Write [`old_totals`] into a fresh database, then start a test network whose node 0 serves
    /// the query API on it, with or without `--prune`.
    async fn start_node_on_old_totals(prune: bool) -> OldTotalsNode {
        use espresso_types::TEST_UPGRADE;
        use test_utils::reserve_tcp_port;

        use crate::{
            api::{
                Options as ApiOptions,
                options::Query,
                test_helpers::{TestNetwork, TestNetworkConfigBuilder},
            },
            testing::TestConfigBuilder,
        };

        let db = TmpDb::init().await;
        let storage = SqlStorage::connect(
            Config::try_from(&tmp_options(&db)).unwrap(),
            StorageConnectionType::Query,
        )
        .await
        .unwrap();
        let mut tx = storage.write().await.unwrap();
        for (height, namespace, num_transactions, payload_size) in old_totals() {
            super::super::qs::query(
                "INSERT INTO aggregate (height, namespace, num_transactions, payload_size)
                 VALUES ($1, $2, $3, $4)",
            )
            .bind(height)
            .bind(namespace)
            .bind(num_transactions)
            .bind(payload_size)
            .execute(tx.as_mut())
            .await
            .unwrap();
        }
        tx.commit().await.unwrap();
        assert_eq!(aggregate_rows(&storage).await, old_totals());

        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let mut db_opt = tmp_options(&db);
        db_opt.prune = prune;
        let config = TestNetworkConfigBuilder::default()
            .api_config(ApiOptions::with_port(port).query_sql(Query::default(), db_opt))
            .network_config(TestConfigBuilder::default().build())
            .build();
        let network = TestNetwork::new(config, TEST_UPGRADE).await;
        OldTotalsNode {
            _network: network,
            storage,
            port,
            _db: db,
        }
    }

    /// Every row of the totals as (height, namespace, transactions, bytes), in key order.
    async fn aggregate_rows(storage: &SqlStorage) -> Vec<(i64, i64, i64, i64)> {
        let mut tx = storage.read().await.unwrap();
        query_as(
            "SELECT height, namespace, num_transactions, payload_size FROM aggregate
              ORDER BY height, namespace",
        )
        .fetch_all(tx.as_mut())
        .await
        .unwrap()
    }

    /// The top height of the chain [`leaf_chain_storage`] builds.
    const CHAIN_TOP: u64 = 10;

    /// A cert2 finalizing `leaf`. The server does not check its signatures, so it has none.
    fn cert2_finalizing(leaf: &LeafQueryData<SeqTypes>) -> espresso_types::Certificate2<SeqTypes> {
        let data = Vote2Data {
            leaf_commit: leaf.leaf().commit(),
            epoch: leaf.qc().data.epoch.unwrap(),
            block_number: leaf.leaf().height(),
        };
        espresso_types::Certificate2::new(
            data.clone(),
            data.commit(),
            leaf.leaf().view_number(),
            None,
            PhantomData,
        )
    }

    /// A chain of `version` leaves at heights `0..=CHAIN_TOP`, indexed by height, and storage
    /// holding its leaves at the `stored` heights and a cert2 for its leaf at each `cert2s` height.
    async fn leaf_chain_storage(
        version: Version,
        stored: impl IntoIterator<Item = u64>,
        cert2s: &[u64],
    ) -> (TmpDb, SqlStorage, Vec<Leaf2>) {
        let leaves = leaf_chain(0..=CHAIN_TOP, version).await;
        store_leaf_chain(leaves, stored, cert2s).await
    }

    /// Storage holding `leaves`, which are indexed by height, at the `stored` heights and a cert2
    /// for the leaf at each `cert2s` height.
    async fn store_leaf_chain(
        leaves: Vec<LeafQueryData<SeqTypes>>,
        stored: impl IntoIterator<Item = u64>,
        cert2s: &[u64],
    ) -> (TmpDb, SqlStorage, Vec<Leaf2>) {
        let db = TmpDb::init().await;
        let storage = SqlStorage::connect(
            Config::try_from(&tmp_options(&db)).unwrap(),
            StorageConnectionType::Query,
        )
        .await
        .unwrap();
        let mut tx = storage.write().await.unwrap();
        for height in stored {
            tx.insert_leaf(&leaves[height as usize]).await.unwrap();
        }
        for &height in cert2s {
            tx.insert_cert2(height, cert2_finalizing(&leaves[height as usize]))
                .await
                .unwrap();
        }
        Transaction::commit(tx).await.unwrap();
        let leaves = leaves.iter().map(|leaf| leaf.leaf().clone()).collect();
        (db, storage, leaves)
    }

    /// Every height except `missing`, up to the top of the chain.
    fn all_heights_but(missing: u64) -> impl Iterator<Item = u64> {
        (0..=CHAIN_TOP).filter(move |&height| height != missing)
    }

    /// The size of `leaf` in a leaf chain response.
    fn size(leaf: &Leaf2) -> usize {
        bincode::serialized_size(leaf).unwrap() as usize
    }

    fn heights(leaves: &[Leaf2]) -> Vec<u64> {
        leaves.iter().map(Leaf2::height).collect()
    }

    /// When the whole chain fits, it runs from the requested height to the leaf that the earliest
    /// cert2 at or above that height finalizes.
    #[tokio::test]
    #[test_log::test]
    async fn test_leaf_chain_within_whole_chain() {
        let (_db, storage, leaves) =
            leaf_chain_storage(NEW_PROTOCOL_VERSION, 0..=CHAIN_TOP, &[8, 10]).await;

        let chain = leaf_chain_within(&storage, 3, LEAF_CHAIN_RESPONSE_BYTES)
            .await
            .unwrap();
        assert_eq!(heights(&chain), [3, 4, 5, 6, 7, 8]);
        assert_eq!(chain, leaves[3..=8].to_vec());
    }

    /// A chain that does not fit keeps the longest run from the requested height whose leaves fit
    /// along with the final leaf, which still ends it.
    #[tokio::test]
    #[test_log::test]
    async fn test_leaf_chain_within_cut_at_byte_boundary() {
        let (_db, storage, leaves) =
            leaf_chain_storage(NEW_PROTOCOL_VERSION, 0..=CHAIN_TOP, &[8]).await;
        let fits = size(&leaves[3]) + size(&leaves[4]) + size(&leaves[8]);

        let chain = leaf_chain_within(&storage, 3, fits).await.unwrap();
        assert_eq!(heights(&chain), [3, 4, 8]);
        assert_eq!(
            chain,
            [leaves[3].clone(), leaves[4].clone(), leaves[8].clone()]
        );

        let chain = leaf_chain_within(&storage, 3, fits - 1).await.unwrap();
        assert_eq!(heights(&chain), [3, 8]);
        assert_eq!(chain, [leaves[3].clone(), leaves[8].clone()]);
    }

    /// The leaves of a chain are in digest form while the node still has their SLH-DSA signatures,
    /// so a chain takes little room. That includes the requested and the final leaf.
    #[tokio::test]
    #[test_log::test]
    async fn test_leaf_chain_within_is_in_digest_form() {
        let upgrade = Upgrade::trivial(SLH_DSA_VERSION);
        let leaves = custom_leaf_chain(upgrade, 0..=CHAIN_TOP, |proposal| {
            let height = proposal.block_header.height();
            proposal.justify_qc.signatures = Some(slh_dsa_filler(height as u8));
        })
        .await;
        let (_db, storage, leaves) = store_leaf_chain(leaves, 0..=CHAIN_TOP, &[8]).await;
        assert!(size(&leaves[4]) > ConsensusParameterSet::SIGNATURE_LEN);

        assert_eq!(storage.get_leaf(4).await.unwrap(), leaves[4]);

        let digest_form = leaves[3..=8]
            .iter()
            .map(|leaf| leaf.clone().strip_signatures().0)
            .collect::<Vec<_>>();
        let fits = digest_form.iter().map(size).sum();
        assert!(fits < ConsensusParameterSet::SIGNATURE_LEN);
        let chain = leaf_chain_within(&storage, 3, fits).await.unwrap();
        assert_eq!(chain, digest_form);
        let chain = leaf_chain_within(&storage, 8, fits).await.unwrap();
        assert_eq!(chain, digest_form[5..]);
    }

    #[test]
    fn test_stripping_is_off_by_default() {
        let mut opt = SqlOptions::default();
        assert!(SignatureStripper::new(&opt).is_none());

        opt.strip_signatures = true;
        let stripper = SignatureStripper::new(&opt).unwrap();
        assert_eq!(stripper.retained_epochs, 1);
    }

    /// The task asks peers for the leaf and the cert2 that end an epoch if they are missing, or if
    /// the cert2 lacks its signatures or is for another leaf, and then strips the epoch. A
    /// lightweight node does too, although its data source fetches no cert2s.
    #[tokio::test]
    #[test_log::test]
    async fn test_signature_stripper_fetches_a_missing_epoch_end() {
        let chain = custom_leaf_chain(Upgrade::trivial(SLH_DSA_VERSION), 0..=CHAIN_TOP, |leaf| {
            leaf.justify_qc.signatures = Some(slh_dsa_filler(leaf.block_header.height() as u8));
        })
        .await;
        let leaf = chain[5].clone();
        let mut boundary = cert2_finalizing(&leaf);
        boundary.signatures = Some(slh_dsa_filler(0));
        let answer = boundary.clone();
        let peer = Router::new()
            .route("/availability/leaf/5", get(async || Json(leaf)))
            .route("/availability/cert2/5", get(async || Json(answer)));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        spawn(async move { axum::serve(listener, peer).await.unwrap() });
        let peer = TrustedQueryServiceProvider::new(url.parse().unwrap());

        let (digest_form, _) = boundary.clone().strip_signatures();
        let mut other = cert2_finalizing(&chain[4]);
        other.signatures = Some(slh_dsa_filler(1));
        for (missing_leaf, stored_cert2) in [
            (None, None),
            (None, Some(digest_form)),
            (None, Some(other)),
            (Some(5), None),
        ] {
            let stored = (0..=CHAIN_TOP).filter(|height| Some(*height) != missing_leaf);
            let (db, storage, leaves) = store_leaf_chain(chain.clone(), stored, &[7]).await;
            if let Some(cert2) = stored_cert2 {
                let mut tx = storage.write().await.unwrap();
                tx.insert_cert2(5, cert2).await.unwrap();
                Transaction::commit(tx).await.unwrap();
            }
            let provider = Provider::default().with_leaf_provider(peer.clone());
            let mut opt = tmp_options(&db);
            opt.lightweight = true;
            let opt = Options::try_from(opt).unwrap();
            let ds = DataSource::create(opt, provider, false).await.unwrap();
            let stripper = SignatureStripper { retained_epochs: 0 };

            // One run of the task is enough: it does not wait for its next round after the fetch.
            let task = spawn(stripper.run(ds.clone(), peer.clone(), ready(Some(5))));
            timeout(Duration::from_secs(60), async {
                while ds.load_stripped_height().await.unwrap().is_none() {
                    sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .expect("the epoch was not stripped");
            task.abort();
            let kept = storage.load_cert2(5).await.unwrap();
            assert_eq!(kept.as_ref(), Some(&boundary));
            let stripped = leaves[5].clone().strip_signatures().0;
            assert_eq!(storage.get_leaf(5).await.unwrap(), stripped);
            assert_eq!(storage.get_leaf(6).await.unwrap(), leaves[6]);
        }
    }

    /// A light client gets everything it needs from a node that stripped the epochs, and checks the
    /// signatures of the stake tables on the way. Epochs 1 and 2 sign with BLS, as after the
    /// upgrade, and the next ones with SLH-DSA.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_light_client_reads_from_a_stripped_node() {
        const EPOCH_HEIGHT: u64 = 10;
        /// In epoch 5, which is not complete.
        const TIP: usize = 44;
        const STRIPPED: usize = 23;

        let chain = TestClient::with_epoch_height(EPOCH_HEIGHT);
        chain.sign_with_slh_dsa().await;
        chain.register_network_info().await;
        chain.serve_cert2s().await;
        chain.set_upgrade(1, SLH_DSA_VERSION).await;
        let (_db, url) = serve_stripped_chain(&chain, EPOCH_HEIGHT, TIP).await;
        let genesis = chain.genesis().await;
        let connect = async || {
            let db = LightClientSqliteOptions::default().connect().await.unwrap();
            let server = QueryServiceClient::new(url.clone());
            LightClient::from_genesis(db, server, genesis.clone())
        };

        // From genesis on, only the cert2 of the last block of the epoch proves the leaf.
        let client = connect().await;
        let whole = chain.leaf(STRIPPED).await;
        let leaf = client.fetch_leaf(LeafId::Number(STRIPPED)).await.unwrap();
        assert_eq!(leaf.hash(), whole.hash());
        assert_eq!(leaf.header(), whole.header());
        assert!(leaf.leaf().has_digest_form());
        assert!(!whole.leaf().has_digest_form());

        // The same under a leaf that the client trusts, by number and by hash.
        let client = connect().await;
        client.fetch_leaf(LeafId::Number(TIP - 2)).await.unwrap();
        for id in [LeafId::Number(STRIPPED), LeafId::Hash(whole.hash())] {
            let leaf = client.fetch_leaf(id).await.unwrap();
            assert_eq!(leaf.hash(), whole.hash());
        }

        // The leaves and headers of an epoch and across its end.
        for (start, end) in [(21, 26), (28, 33)] {
            let client = connect().await;
            let leaves = client.fetch_leaves_in_range(start, end).await.unwrap();
            for (height, leaf) in (start..end).zip(leaves) {
                assert_eq!(leaf.hash(), chain.leaf(height).await.hash());
            }
        }

        // The stake table of epoch 5 needs the root of epoch 3, and so on.
        let client = connect().await;
        client.quorum_for_epoch(EpochNumber::new(5)).await.unwrap();

        // The server keeps one cert2 for each epoch. The others are gone, as if it never had them.
        let client = connect().await;
        assert!(client.fetch_certificate2(30).await.unwrap().is_some());
        let err = client
            .fetch_certificate2(STRIPPED as u64)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("deleted"), "{err:#}");
    }

    /// Serves `chain` up to `tip` from a node that deleted the signatures of the complete epochs.
    async fn serve_stripped_chain(
        chain: &TestClient,
        epoch_height: u64,
        tip: usize,
    ) -> (TmpDb, Url) {
        /// Shorter than the way from most leaves to the end of their epoch.
        const RANGE_LIMIT: usize = 5;

        let db = TmpDb::init().await;
        let opt = Options::try_from(tmp_options(&db)).unwrap();
        let ds = DataSource::create(opt, Provider::default(), false)
            .await
            .unwrap();
        chain.leaf(tip).await;
        let leaves = chain.get_leaves_in_range(0, tip + 1).await.unwrap();
        store_leaves_and_state(&ds, &leaves, leaves.len() as u64).await;
        let mut tx = ds.write().await.unwrap();
        for height in 1..=tip as u64 {
            let cert2 = chain.cert2(height).await.unwrap().unwrap();
            tx.insert_cert2(height, cert2).await.unwrap();
        }
        Transaction::commit(tx).await.unwrap();
        let cfg = StripCfg {
            epoch_height,
            retained_epochs: 0,
        };
        let unproven = ds.inner().strip_signatures::<SeqTypes>(&cfg).await.unwrap();
        assert_eq!(unproven, None);

        // Nothing on this node knows the events of the mock stake table, so `chain` serves them.
        let events = chain.clone();
        let stake_table = async move |headers: HeaderMap, Path(epoch): Path<u64>| {
            let events = events.stake_table_events(EpochNumber::new(epoch)).await;
            respond(&headers, Ok::<_, ServerError>(events.unwrap()))
        };
        let state = Arc::new(StorageState::new(ds, ApiState::new(pending())));
        let node = NodeApiStateImpl::new(state)
            .with_small_object_range_limit(RANGE_LIMIT.try_into().unwrap());
        let router = espresso_api::create_router_v1(node)
            .route("/light-client/stake-table/{epoch}", get(stake_table))
            .fallback(async |uri: Uri| Redirect::temporary(&format!("/v1{uri}")));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        spawn(async move { axum::serve(listener, router).await.unwrap() });
        (db, url.parse().unwrap())
    }

    /// A node that stripped an epoch still serves the leaves that catchup asks for near its end, over
    /// HTTP and over request-response: the epoch root, the first transition block and the last block.
    /// Each comes in digest form, as do the timeout and upgrade certificates on the way to the last
    /// block, whose cert2 proves them.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_catchup_from_a_stripped_node() {
        /// The last block of the first epoch, which the test network does not get to by itself.
        const LAST: u64 = 10_000;
        let port = reserve_tcp_port().expect("OS should have ephemeral ports available");
        let db = TmpDb::init().await;
        let config = TestNetworkConfigBuilder::<5, _, _>::with_num_nodes()
            .api_config(DataSource::options(&db, api::Options::with_port(port)))
            .network_config(TestConfigBuilder::default().build())
            .build();
        let network = TestNetwork::new(config, TEST_UPGRADE).await;
        let cfg = Config::try_from(&tmp_options(&db)).unwrap();
        let storage = SqlStorage::connect(cfg, StorageConnectionType::Query)
            .await
            .unwrap();

        let leaves = slh_dsa_epoch_end(LAST).await;
        let leaf_at = |height: u64| leaves.iter().find(|leaf| leaf.height() == height).unwrap();
        let (coordinator, cert2) = slh_dsa_finality(leaf_at(LAST));
        let mut earlier_cert2 = cert2_finalizing(leaf_at(LAST - 2));
        earlier_cert2.signatures = Some(slh_dsa_filler(0));
        serializable_retry!(storage, || async {
            let mut tx = storage.write().await?;
            tx.insert_leaf_range(&leaves).await?;
            tx.insert_cert2(LAST - 2, earlier_cert2.clone()).await?;
            tx.insert_cert2(LAST, cert2.clone()).await?;
            Transaction::commit(tx).await
        })
        .await
        .unwrap();
        let cfg = StripCfg {
            epoch_height: LAST,
            retained_epochs: 0,
        };
        let unproven = storage.strip_signatures::<SeqTypes>(&cfg).await.unwrap();
        assert_eq!(unproven, None);

        let url: Url = format!("http://localhost:{port}").parse().unwrap();
        let http = StatePeers::<SequencerApiVersion>::from_urls(
            vec![url.clone()],
            BackoffParams::default(),
            Duration::from_secs(5),
            &NoMetrics,
        );
        let providers: [&dyn StateCatchup; 2] =
            [&http, &network.peers[0].request_response_protocol];
        for provider in providers {
            for height in [LAST - 5, LAST - 3, LAST] {
                let fetch = provider.fetch_leaf(coordinator.clone(), height);
                let leaf = timeout(Duration::from_secs(60), fetch).await;
                let stripped = leaf_at(height).leaf().clone().strip_signatures().0;
                assert_eq!(leaf.expect("no peer served the leaf").unwrap(), stripped);
            }
        }

        let client = Client::<ClientErr, SequencerApiVersion>::new(url);
        for module in ["availability/cert2/9998", "catchup/9998/cert2"] {
            let cert2 = client.get::<espresso_types::Certificate2<SeqTypes>>(module);
            assert_eq!(cert2.send().await.unwrap_err().status, StatusCode::GONE);
        }
        for module in ["availability/cert2/10000", "catchup/10000/cert2"] {
            let kept = client.get::<espresso_types::Certificate2<SeqTypes>>(module);
            assert_eq!(kept.send().await.unwrap(), cert2);
        }
    }

    /// The leaves around the end of an epoch at height `last`, up to the first block of the next
    /// one. Each has SLH-DSA certificates with filler signatures: a QC, and in one leaf each the
    /// certificate of a timeout and of an upgrade.
    async fn slh_dsa_epoch_end(last: u64) -> Vec<LeafQueryData<SeqTypes>> {
        let upgrade = Upgrade::trivial(SLH_DSA_VERSION);
        custom_leaf_chain(upgrade, last - 7..=last + 1, |proposal| {
            let height = proposal.block_header.height();
            let filler = slh_dsa_filler(height as u8);
            proposal.view_change_evidence = (height == last - 2).then(|| timeout_evidence(&filler));
            proposal.upgrade_certificate = (height == last - 1).then(|| {
                let data = UpgradeProposalData {
                    old_version: SLH_DSA_VERSION,
                    new_version: SLH_DSA_VERSION,
                    new_version_hash: vec![],
                    old_version_last_view: ViewNumber::new(last + 10),
                    new_version_first_view: ViewNumber::new(last + 11),
                    decide_by: ViewNumber::new(last + 5),
                };
                let (commit, view) = (data.commit(), ViewNumber::new(height - 1));
                UpgradeCertificate::new(data, commit, view, Some(filler.clone()), PhantomData)
            });
            proposal.justify_qc.signatures = Some(filler);
        })
        .await
    }

    /// A cert2 for `leaf`, the last block of the first epoch, and a coordinator with the SLH-DSA
    /// stake table that signed it.
    fn slh_dsa_finality(
        leaf: &LeafQueryData<SeqTypes>,
    ) -> (
        EpochMembershipCoordinator<SeqTypes>,
        espresso_types::Certificate2<SeqTypes>,
    ) {
        let secret = SlhDsaPrivKey::from_seed(&[9; 48]).unwrap();
        let key = PubKey::SlhDsa(secret.public_key());
        let bls =
            ValidatorConfig::<SeqTypes>::generated_from_seed_indexed([0; 32], 0, U256::ONE, true);
        let validator = PeerConfig {
            stake_table_entry: key.stake_table_entry(U256::ONE),
            ..bls.public_config()
        };
        let entries = [validator.stake_table_entry.clone()];
        let members = vec![validator];
        let committees = EpochCommittees::new(
            members.clone(),
            members,
            None,
            Fetcher::mock(),
            leaf.height(),
            EpochNumber::new(1),
        )
        .unwrap();
        let coordinator = EpochMembershipCoordinator::new(
            committees,
            NonZeroU64::new(leaf.height()).unwrap(),
            &TestStorage::default(),
        );

        let data = Vote2Data {
            leaf_commit: leaf.leaf().commit(),
            epoch: EpochNumber::new(1),
            block_number: leaf.height(),
        };
        let view = leaf.leaf().view_number();
        let lock = UpgradeLock::<SeqTypes>::new(Upgrade::trivial(NEW_PROTOCOL_VERSION));
        let commit = VersionedVoteData::new_infallible(data.clone(), view, &lock).commit();
        let private_key = ConsensusPrivKey::new(bls.private_key.bls().clone(), Some(secret));
        let signature = PubKey::sign(&private_key, commit.as_ref(), SchemeId::SlhDsa).unwrap();
        let params = PubKey::public_parameter(&entries, U256::ONE);
        let signatures = PubKey::assemble(&params, &BTreeMap::from([(0, signature)])).unwrap();
        let cert2 =
            espresso_types::Certificate2::create_signed_certificate(commit, data, signatures, view);
        (coordinator, cert2)
    }

    /// An SLH-DSA certificate of one signer, whose signature is `fill` over and over. Assembling
    /// and storing a certificate does not check it.
    fn slh_dsa_filler(fill: u8) -> ConsensusQc {
        let key = [0; ConsensusParameterSet::PUBLIC_KEY_LEN];
        let entries = [StakeTableEntry {
            stake_key: SlhDsaPubKey::try_from(&key[..]).unwrap(),
            stake_amount: U256::ONE,
        }];
        let params = CertificateParams {
            entries: &entries,
            threshold: U256::ONE,
        };
        let signature = vec![fill; ConsensusParameterSet::SIGNATURE_LEN];
        let signatures = BTreeMap::from([(0, signature.try_into().unwrap())]);
        ConsensusQc::SlhDsa(SlhDsaQc::assemble(&params, &signatures).unwrap())
    }

    /// A leaf range is limited in leaves, not in bytes, so it relies on the digest form: 500 leaves
    /// with the certificates of a mainnet quorum are over a gigabyte whole. This reads a few such
    /// leaves from a node that has their signatures.
    #[tokio::test]
    #[test_log::test]
    async fn test_slh_dsa_leaf_range_size() {
        const RANGE: usize = 500;
        const MAX_BYTES: usize = 2_000_000;
        const STORED: u64 = 3;
        let certificate = mainnet_quorum_certificate();
        for timeout in [false, true] {
            let upgrade = Upgrade::trivial(SLH_DSA_VERSION);
            let leaves = custom_leaf_chain(upgrade, 0..=STORED, |proposal| {
                proposal.justify_qc.signatures = Some(certificate.clone());
                proposal.view_change_evidence = timeout.then(|| timeout_evidence(&certificate));
            })
            .await;
            let range_size = |leaves: &[LeafQueryData<SeqTypes>]| {
                RANGE * serde_json::to_vec(leaves).unwrap().len() / leaves.len()
            };
            assert!(range_size(&leaves) > 100 * MAX_BYTES);

            let (_db, storage, _) = store_leaf_chain(leaves, 0..=STORED, &[]).await;
            let mut tx = storage.read().await.unwrap();
            let served = tx.get_leaf_ranges(&[0..2, 2..STORED + 1]).await.unwrap();
            assert_eq!(served.len() as u64, STORED + 1);
            assert!(range_size(&served) < MAX_BYTES, "{}", range_size(&served));
        }
    }

    /// A certificate of 66 signers out of 91, as a mainnet quorum has.
    fn mainnet_quorum_certificate() -> ConsensusQc {
        let key = [0; ConsensusParameterSet::PUBLIC_KEY_LEN];
        let entries = vec![
            StakeTableEntry {
                stake_key: SlhDsaPubKey::try_from(&key[..]).unwrap(),
                stake_amount: U256::ONE,
            };
            91
        ];
        let params = CertificateParams {
            entries: &entries,
            threshold: U256::from(66),
        };
        let signature = |signer: u8| {
            let bytes = vec![signer; ConsensusParameterSet::SIGNATURE_LEN];
            bytes.try_into().unwrap()
        };
        let signatures = (0..66).map(|i| (i, signature(i as u8))).collect();
        ConsensusQc::SlhDsa(SlhDsaQc::assemble(&params, &signatures).unwrap())
    }

    /// The evidence of a timed out view, with the certificate of its lock.
    fn timeout_evidence(certificate: &ConsensusQc) -> ViewChangeEvidence2<SeqTypes> {
        let lock = QuorumData2 {
            leaf_commit: Commitment::from_raw([1; 32]),
            epoch: Some(EpochNumber::new(1)),
            block_number: Some(1),
        };
        let (view, signatures) = (ViewNumber::new(1), Some(certificate.clone()));
        let lock_cert = QuorumCertificate2::new(lock, lock.commit(), view, signatures, PhantomData);
        ViewChangeEvidence2::Timeout3(TimeoutCertificate3 {
            view_number: view,
            epoch: EpochNumber::new(1),
            latest: LatestTimeoutSignatures {
                lock_cert: Some(lock_cert),
                signatures: certificate.clone(),
            },
            earlier: vec![],
        })
    }

    /// The requested leaf and the final leaf are returned even when they alone do not fit.
    #[tokio::test]
    #[test_log::test]
    async fn test_leaf_chain_within_zero_bytes() {
        let (_db, storage, leaves) =
            leaf_chain_storage(NEW_PROTOCOL_VERSION, 0..=CHAIN_TOP, &[8]).await;

        let chain = leaf_chain_within(&storage, 3, 0).await.unwrap();
        assert_eq!(heights(&chain), [3, 8]);
        assert_eq!(chain, [leaves[3].clone(), leaves[8].clone()]);
    }

    /// A request for the final leaf itself returns that leaf alone, whatever the byte limit.
    #[tokio::test]
    #[test_log::test]
    async fn test_leaf_chain_within_requested_leaf_is_final() {
        let (_db, storage, leaves) =
            leaf_chain_storage(NEW_PROTOCOL_VERSION, 0..=CHAIN_TOP, &[8]).await;

        for max_bytes in [LEAF_CHAIN_RESPONSE_BYTES, 0] {
            let chain = leaf_chain_within(&storage, 8, max_bytes).await.unwrap();
            assert_eq!(chain, [leaves[8].clone()], "max_bytes {max_bytes}");
        }
    }

    /// Without a cert2 at or above the requested height there is no chain to return.
    #[tokio::test]
    #[test_log::test]
    async fn test_leaf_chain_within_no_cert2() {
        let (_db, storage, _) = leaf_chain_storage(NEW_PROTOCOL_VERSION, 0..=CHAIN_TOP, &[5]).await;

        leaf_chain_within(&storage, 6, LEAF_CHAIN_RESPONSE_BYTES)
            .await
            .unwrap_err();
    }

    /// A certificate that is missing because it was stripped is told apart from one the node never
    /// had. The boundary cert2, which is kept, is served and still ends a leaf chain.
    #[tokio::test]
    #[test_log::test]
    async fn test_stripped_certificate_is_a_typed_error() {
        let (_db, storage, leaves) =
            leaf_chain_storage(NEW_PROTOCOL_VERSION, 0..=CHAIN_TOP, &[5]).await;
        let stripped = StrippedHeight {
            first_height: 2,
            height: 8,
            epoch_height: 5,
        };
        DataSource::set_stripped_height(&storage, stripped)
            .await
            .unwrap();
        let is_stripped =
            |err: anyhow::Error| matches!(err.downcast_ref(), Some(AvailabilityError::Stripped(_)));

        // An older cert2 has BLS signatures, so this node lacks it but did not delete it.
        assert_eq!(storage.load_cert2(1).await.unwrap(), None);
        assert!(is_stripped(storage.load_cert2(3).await.unwrap_err()));
        assert_eq!(storage.load_cert2(9).await.unwrap(), None);
        let boundary = storage.load_cert2(5).await.unwrap().unwrap();
        assert_eq!(boundary.data.leaf_commit, leaves[5].commit());

        let within = |height| leaf_chain_within(&storage, height, LEAF_CHAIN_RESPONSE_BYTES);
        assert_eq!(within(3).await.unwrap(), leaves[3..=5].to_vec());
        assert!(is_stripped(within(7).await.unwrap_err()));
        assert!(!is_stripped(within(9).await.unwrap_err()));
    }

    /// Without the requested leaf there is no chain to return.
    #[tokio::test]
    #[test_log::test]
    async fn test_leaf_chain_within_requested_leaf_missing() {
        let (_db, storage, _) =
            leaf_chain_storage(NEW_PROTOCOL_VERSION, all_heights_but(3), &[8]).await;

        leaf_chain_within(&storage, 3, LEAF_CHAIN_RESPONSE_BYTES)
            .await
            .unwrap_err();
    }

    /// Without the leaf the cert2 finalizes, nothing proves the requested leaf finalized.
    #[tokio::test]
    #[test_log::test]
    async fn test_leaf_chain_within_final_leaf_missing() {
        let (_db, storage, _) =
            leaf_chain_storage(NEW_PROTOCOL_VERSION, all_heights_but(8), &[8]).await;

        leaf_chain_within(&storage, 3, LEAF_CHAIN_RESPONSE_BYTES)
            .await
            .unwrap_err();
    }

    /// A leaf missing between the requested leaf and the final leaf ends the run, even when
    /// everything else would fit.
    #[tokio::test]
    #[test_log::test]
    async fn test_leaf_chain_within_missing_middle_leaf_ends_run() {
        let (_db, storage, leaves) =
            leaf_chain_storage(NEW_PROTOCOL_VERSION, all_heights_but(5), &[8]).await;

        let chain = leaf_chain_within(&storage, 3, usize::MAX).await.unwrap();
        assert_eq!(heights(&chain), [3, 4, 8]);
        assert_eq!(
            chain,
            [leaves[3].clone(), leaves[4].clone(), leaves[8].clone()]
        );
    }

    /// Asking again from the first missing height of each cut response covers the whole chain,
    /// each height once, and every response ends with the same final leaf.
    #[tokio::test]
    #[test_log::test]
    async fn test_leaf_chain_within_parts_cover_chain() {
        let (_db, storage, leaves) =
            leaf_chain_storage(NEW_PROTOCOL_VERSION, 0..=CHAIN_TOP, &[9]).await;
        let max_bytes = size(&leaves[1]) + size(&leaves[2]) + size(&leaves[9]);

        let mut covered = vec![];
        let mut parts = 0;
        let mut from = 1;
        loop {
            assert!(parts < 9, "too many parts; covered {covered:?}");
            let part = leaf_chain_within(&storage, from, max_bytes).await.unwrap();
            parts += 1;
            assert_eq!(part.first().unwrap().height(), from, "{:?}", heights(&part));
            assert_eq!(part.last().unwrap(), &leaves[9], "{:?}", heights(&part));

            let (_, run) = part.split_last().unwrap();
            covered.extend(heights(run));
            let whole = heights(&part).windows(2).all(|w| w[1] == w[0] + 1);
            if whole {
                break;
            }
            from = run.last().unwrap().height() + 1;
        }
        covered.push(9);

        assert_eq!(covered, (1..=9).collect::<Vec<_>>());
        assert!(parts > 1, "the chain was not cut");
    }

    /// A legacy leaf still gets the 3-chain that decides it, and the byte limit does not cut it.
    #[tokio::test]
    #[test_log::test]
    async fn test_leaf_chain_within_legacy_3_chain() {
        let (_db, storage, leaves) = leaf_chain_storage(EPOCH_VERSION, 0..=CHAIN_TOP, &[]).await;

        let chain = leaf_chain_within(&storage, 3, 0).await.unwrap();
        assert_eq!(heights(&chain), [3, 4, 5]);
        assert_eq!(chain, leaves[3..=5].to_vec());
        assert_eq!(
            chain,
            CatchupStorage::get_leaf_chain(&storage, 3).await.unwrap()
        );
    }

    /// A leaf chain served to a peer without the leaf the cert2 finalizes proves nothing, so the
    /// catchup storage reports an error instead.
    #[tokio::test]
    #[test_log::test]
    async fn test_leaf_chain_within_get_leaf_chain_final_leaf_missing() {
        let (_db, storage, _) =
            leaf_chain_storage(NEW_PROTOCOL_VERSION, all_heights_but(8), &[8]).await;

        let result = CatchupStorage::get_leaf_chain(&storage, 3).await;
        assert!(
            result.is_err(),
            "expected an error, got leaves {:?}",
            result.map(|chain| heights(&chain))
        );
    }

    /// The top height of the chain [`long_leaf_chain_storage`] builds: long enough that leaves
    /// read many heights at a time take more than one read.
    const LONG_CHAIN_TOP: u64 = 150;

    /// Like [`leaf_chain_storage`] for new-protocol leaves, but the chain runs up to
    /// [`LONG_CHAIN_TOP`].
    async fn long_leaf_chain_storage(
        stored: impl IntoIterator<Item = u64>,
        cert2s: &[u64],
    ) -> (TmpDb, SqlStorage, Vec<Leaf2>) {
        let db = TmpDb::init().await;
        let storage = SqlStorage::connect(
            Config::try_from(&tmp_options(&db)).unwrap(),
            StorageConnectionType::Query,
        )
        .await
        .unwrap();
        let leaves = leaf_chain(0..=LONG_CHAIN_TOP, NEW_PROTOCOL_VERSION).await;
        let mut tx = storage.write().await.unwrap();
        for height in stored {
            tx.insert_leaf(&leaves[height as usize]).await.unwrap();
        }
        for &height in cert2s {
            tx.insert_cert2(height, cert2_finalizing(&leaves[height as usize]))
                .await
                .unwrap();
        }
        Transaction::commit(tx).await.unwrap();
        let leaves = leaves.iter().map(|leaf| leaf.leaf().clone()).collect();
        (db, storage, leaves)
    }

    /// The leaves at `run`, then the leaf at `final_height`.
    fn run_then_final(
        leaves: &[Leaf2],
        run: std::ops::RangeInclusive<u64>,
        final_height: u64,
    ) -> Vec<Leaf2> {
        let mut chain: Vec<_> = run.map(|height| leaves[height as usize].clone()).collect();
        chain.push(leaves[final_height as usize].clone());
        chain
    }

    /// A long chain that fits is returned whole, every leaf once and in order.
    #[tokio::test]
    #[test_log::test]
    async fn test_leaf_chain_within_reads_past_one_window() {
        let (_db, storage, leaves) = long_leaf_chain_storage(0..=LONG_CHAIN_TOP, &[140]).await;

        let chain = leaf_chain_within(&storage, 3, usize::MAX).await.unwrap();
        assert_eq!(heights(&chain), (3..=140).collect::<Vec<_>>());
        assert_eq!(chain, leaves[3..=140].to_vec());
    }

    /// A leaf missing far above the requested height ends the run there, and the final leaf
    /// still ends the chain.
    #[tokio::test]
    #[test_log::test]
    async fn test_leaf_chain_within_missing_leaf_in_a_later_window() {
        let stored = (0..=LONG_CHAIN_TOP).filter(|&height| height != 100);
        let (_db, storage, leaves) = long_leaf_chain_storage(stored, &[140]).await;

        let chain = leaf_chain_within(&storage, 3, usize::MAX).await.unwrap();
        let expected = run_then_final(&leaves, 3..=99, 140);
        assert_eq!(heights(&chain), heights(&expected));
        assert_eq!(chain, expected);
    }

    /// A long chain is cut at the byte limit wherever that falls: far above the requested height,
    /// and next to each height where a read of [`LEAF_READ_WINDOW`] heights can end.
    #[tokio::test]
    #[test_log::test]
    async fn test_leaf_chain_within_cut_in_a_later_window() {
        let (_db, storage, leaves) = long_leaf_chain_storage(0..=LONG_CHAIN_TOP, &[140]).await;
        // Reads start above the requested height 3, so the k-th read ends at 3 + k * window and
        // the next one starts right after it. 90 is far inside a window.
        let mut cuts: Vec<u64> = (1..)
            .map(|k| 3 + k * LEAF_READ_WINDOW)
            .take_while(|&end| end + 1 < 140)
            .flat_map(|end| [end, end + 1])
            .chain([90])
            .collect();
        cuts.sort();
        cuts.dedup();

        for last in cuts {
            let expected = run_then_final(&leaves, 3..=last, 140);
            let fits: usize = expected.iter().map(size).sum();

            let chain = leaf_chain_within(&storage, 3, fits).await.unwrap();
            assert_eq!(heights(&chain), heights(&expected), "cut after {last}");
            assert_eq!(chain, expected, "cut after {last}");

            let chain = leaf_chain_within(&storage, 3, fits - 1).await.unwrap();
            let expected = run_then_final(&leaves, 3..=last - 1, 140);
            assert_eq!(
                heights(&chain),
                heights(&expected),
                "one byte short of {last}"
            );
            assert_eq!(chain, expected, "one byte short of {last}");
        }
    }

    /// With room for exactly the requested leaf and the final leaf, the chain is those two.
    #[tokio::test]
    #[test_log::test]
    async fn test_leaf_chain_within_room_for_requested_and_final_only() {
        let (_db, storage, leaves) =
            leaf_chain_storage(NEW_PROTOCOL_VERSION, 0..=CHAIN_TOP, &[8]).await;

        let fits = size(&leaves[3]) + size(&leaves[8]);
        let chain = leaf_chain_within(&storage, 3, fits).await.unwrap();
        assert_eq!(heights(&chain), [3, 8]);
        assert_eq!(chain, [leaves[3].clone(), leaves[8].clone()]);
    }

    /// A requested leaf larger than the leaves after it does not move the cut: the run keeps
    /// every leaf that fits, wherever the byte limit falls.
    #[tokio::test]
    #[test_log::test]
    async fn test_leaf_chain_within_cut_after_a_larger_requested_leaf() {
        let (_db, storage, _) = long_leaf_chain_storage([], &[]).await;
        // The DRB result makes the requested leaf at 3 larger than the leaves after it.
        let chain = light_client::testing::custom_leaf_chain(
            Upgrade::trivial(NEW_PROTOCOL_VERSION),
            0..=LONG_CHAIN_TOP,
            |proposal| {
                proposal.next_drb_result = (proposal.block_header.height() == 3).then_some([1; 32]);
            },
        )
        .await;
        let mut tx = storage.write().await.unwrap();
        for leaf in &chain {
            tx.insert_leaf(leaf).await.unwrap();
        }
        tx.insert_cert2(140, cert2_finalizing(&chain[140]))
            .await
            .unwrap();
        Transaction::commit(tx).await.unwrap();
        let leaves: Vec<Leaf2> = chain.iter().map(|leaf| leaf.leaf().clone()).collect();
        assert!(
            size(&leaves[3]) > size(&leaves[4]),
            "the requested leaf is not larger"
        );

        for last in 4..140 {
            let expected = run_then_final(&leaves, 3..=last, 140);
            let fits: usize = expected.iter().map(size).sum();

            let chain = leaf_chain_within(&storage, 3, fits).await.unwrap();
            assert_eq!(heights(&chain), heights(&expected), "cut after {last}");
            assert_eq!(chain, expected, "cut after {last}");

            let chain = leaf_chain_within(&storage, 3, fits - 1).await.unwrap();
            let expected = run_then_final(&leaves, 3..=last - 1, 140);
            assert_eq!(
                heights(&chain),
                heights(&expected),
                "one byte short of {last}"
            );
            assert_eq!(chain, expected, "one byte short of {last}");
        }
    }
}
