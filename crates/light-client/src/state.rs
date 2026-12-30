//! Client-side state used to implement light client fetching and verification.

use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    ops::Range,
    slice,
    sync::Arc,
};

use alloy::primitives::U256;
use anyhow::{Context, Result, anyhow, ensure};
use async_lock::RwLock;
use committable::Committable;
use espresso_types::{
    BLOCK_MERKLE_TREE_HEIGHT, BlockMerkleCommitment, BlockMerkleTree, Certificate2, ChainId,
    DECAF_CHAIN_ID, DrbAndHeaderUpgradeVersion, Header, Leaf2, NamespaceId, PubKey, SeqTypes,
    StakeTableState, Transaction, ValidatorSet,
    v0_3::{StakeTableEvent, consensus_scheme},
};
use futures::future::try_join;
use hotshot_query_service_types::{
    HeightIndexed,
    availability::{BlockQueryData, LeafId, LeafQueryData, PayloadQueryData, VidCommonQueryData},
    node::BlockId,
};
use hotshot_types::{
    data::EpochNumber,
    stake_table::StakeTableEntry,
    utils::{epoch_from_block_number, root_block_in_epoch},
};
use jf_merkle_tree_compat::{AppendableMerkleTreeScheme, MerkleTreeScheme};
use serde::{Deserialize, Serialize};
use vbs::version::{StaticVersionType, Version};
use versions::NEW_PROTOCOL_VERSION;

use crate::{
    client::Client,
    consensus::{
        header::HeaderProof,
        leaf::{LeafProof, LeafProofHint},
        namespace::NamespaceProof,
        payload::PayloadProof,
        quorum::{Quorum, StakeTable, StakeTablePair, StakeTableQuorum},
    },
    metrics::LightClientMetrics,
    storage::{LeafRequest, Storage},
};

/// Initial state for a [`LightClient`].
///
/// This [`Genesis`] forms the root of trust for a light client. It defines the initial stake table
/// which is used to verify blocks before the first epoch, which in turn allows it to verify
/// transitions to subsequent stake tables. Thus, this genesis must be configured correctly (i.e.
/// matching the genesis state of honest HotShot nodes) or else the light client may not operate
/// correctly.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(
    feature = "rlp",
    derive(alloy_rlp::RlpEncodable, alloy_rlp::RlpDecodable)
)]
pub struct Genesis {
    /// The number of blocks in an epoch.
    pub epoch_height: u64,

    /// The first epoch where the stake table came from the contract, rather than the genesis stake
    /// table.
    pub first_epoch_with_dynamic_stake_table: EpochNumber,

    /// The fixed stake table used before epochs begin.
    pub stake_table: Vec<StakeTableEntry<PubKey>>,

    /// Genesis chain id, used to derive Decaf-specific behavior.
    pub chain_id: ChainId,
}

/// Maximum distance between a requested leaf and a `finalized` hint from before 0.8. No header
/// commits to such a leaf, so only a chain of leaves could connect the two, and servers reject or
/// ignore a hint that is further away.
const MAX_FINALIZED_HINT_DISTANCE: u64 = 500;

/// Whether a range fetch writes the leaves it chains to a proven leaf into the cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CacheLeaves {
    Yes,
    No,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "clap", derive(clap::Parser))]
pub struct LightClientOptions {
    /// Maximum number of stake tables to cache in memory at any given time.
    ///
    /// The light client database keeps every stake table, so one evicted from memory is reloaded
    /// from disk rather than rebuilt from peers.
    #[cfg_attr(
        feature = "clap",
        clap(
            long = "light-client-num-stake-tables",
            env = "LIGHT_CLIENT_NUM_STAKE_TABLES",
            default_value = "100",
        )
    )]
    pub num_stake_tables_in_memory: usize,
}

impl Default for LightClientOptions {
    fn default() -> Self {
        Self {
            num_stake_tables_in_memory: 100,
        }
    }
}

/// Client-side state required to implement the light client interface.
///
/// A [`LightClient`] can always be created [from scratch](Self::from_genesis), with no state, since
/// ultimately all data is fetched and verified from external query nodes. However, having some
/// persistent state can make it more efficient to use a [`LightClient`] over a long period of time,
/// as important artifacts can be cached locally, avoiding the need to frequently re-fetch and
/// verify them.
#[derive(Debug)]
pub struct LightClient<P, S> {
    db: P,
    server: S,
    opt: LightClientOptions,

    chain_id: ChainId,
    epoch_height: u64,
    first_epoch_with_dynamic_stake_table: EpochNumber,
    genesis_stake_table: Arc<StakeTable>,

    // We cache stake tables in memory since they are large and expensive to load from the database.
    stake_tables: RwLock<BTreeMap<EpochNumber, Arc<StakeTable>>>,

    pub(crate) metrics: LightClientMetrics,
}

impl<P, S> LightClient<P, S> {
    pub fn into_storage(self) -> P {
        self.db
    }

    pub fn storage(&self) -> &P {
        &self.db
    }

    pub fn into_inner(self) -> S {
        self.server
    }

    pub fn inner(&self) -> &S {
        &self.server
    }
}

impl<P, S> LightClient<P, S>
where
    P: Storage,
    S: Client,
{
    /// Create a light client from scratch, with no state.
    ///
    /// State will automatically be populated as queries are made. The provided genesis becomes the
    /// root of trust for verifying all state that is subsequently loaded by the light client. If
    /// the genesis is not correct (i.e. matching the genesis used by honest HotShot nodes) the
    /// light client may verify incorrect data, or fail to verify correct data.
    pub fn from_genesis(db: P, server: S, genesis: Genesis) -> Self {
        Self::from_genesis_with_options(db, server, genesis, Default::default())
    }

    /// Create a light client from scratch, with no state, using the given options.
    ///
    /// State will automatically be populated as queries are made. The provided genesis becomes the
    /// root of trust for verifying all state that is subsequently loaded by the light client. If
    /// the genesis is not correct (i.e. matching the genesis used by honest HotShot nodes) the
    /// light client may verify incorrect data, or fail to verify correct data.
    pub fn from_genesis_with_options(
        db: P,
        server: S,
        genesis: Genesis,
        opt: LightClientOptions,
    ) -> Self {
        Self {
            db,
            server,
            opt,
            chain_id: genesis.chain_id,
            epoch_height: genesis.epoch_height,
            genesis_stake_table: Arc::new(genesis.stake_table.into()),
            first_epoch_with_dynamic_stake_table: genesis.first_epoch_with_dynamic_stake_table,
            stake_tables: Default::default(),
            metrics: LightClientMetrics::default(),
        }
    }

    pub fn with_metrics(mut self, metrics: LightClientMetrics) -> Self {
        self.metrics = metrics;
        self
    }

    pub fn genesis(&self) -> Genesis {
        Genesis {
            epoch_height: self.epoch_height,
            first_epoch_with_dynamic_stake_table: self.first_epoch_with_dynamic_stake_table,
            stake_table: (*self.genesis_stake_table).clone().into(),
            chain_id: self.chain_id,
        }
    }

    /// Get the number of known blocks in the chain.
    ///
    /// This is equivalent to one more than the block number of the latest known block. The latest
    /// known block may come either from the local light client database or from an untrusted query
    /// service (in which case the corresponding leaf is fetched and verified to ensure there is in
    /// fact such a block). Note however that it is always possible that neither this light client
    /// nor the connected server is aware of the true latest block, and so in rare cases the result
    /// of this method may be an underestimate.
    pub async fn block_height(&self) -> Result<u64> {
        let height = self.verified_block_height().await?;
        self.metrics.set_follower_block_height(height);
        Ok(height)
    }

    async fn verified_block_height(&self) -> Result<u64> {
        let latest_known = self.metrics.db_read(self.db.block_height()).await?;
        let latest_from_server = self.server.block_height().await?;
        if latest_from_server > latest_known {
            // The server claims there is a newer block than we previously knew about. Verify that
            // this is the case by requesting a finality proof for the corresponding leaf.
            if let Err(err) = self
                .fetch_leaf(LeafId::Number(latest_from_server as usize - 1))
                .await
            {
                tracing::warn!(
                    latest_known,
                    latest_from_server,
                    "failed to verify block height claimed by server: {err:#}"
                );
                return Ok(latest_known);
            } else {
                return Ok(latest_from_server);
            }
        }
        Ok(latest_known)
    }

    /// Fetch and verify the requested leaf.
    pub async fn fetch_leaf(&self, id: LeafId<SeqTypes>) -> Result<LeafQueryData<SeqTypes>> {
        self.fetch_leaf_with_quorum(id, |epoch| {
            StakeTableQuorum::new((epoch, self), self.epoch_height)
        })
        .await
    }

    async fn fetch_leaf_with_quorum<Q>(
        &self,
        id: LeafId<SeqTypes>,
        quorum: impl Send + Sync + Fn(EpochNumber) -> Q,
    ) -> Result<LeafQueryData<SeqTypes>>
    where
        Q: Send + Quorum,
    {
        let trusted = match self.cached_leaf(id).await? {
            CachedLeaf::Requested(leaf) => return Ok(leaf),
            CachedLeaf::Trusted(leaf) => Some(leaf),
            CachedLeaf::None => None,
        };
        let trusted = trusted.as_ref().map(LeafQueryData::leaf);
        self.fetch_leaf_from_server(id, trusted, quorum).await
    }

    /// Look for the requested leaf in the cache, or else for one that a proof can be relative to.
    async fn cached_leaf(&self, id: impl Into<LeafRequest>) -> Result<CachedLeaf> {
        let id = id.into();
        if let Some(leaf) = self.metrics.db_read(self.db.leaf_upper_bound(id)).await? {
            return Ok(if leaf_matches_id(&leaf, id) {
                CachedLeaf::Requested(leaf)
            } else {
                CachedLeaf::Trusted(leaf)
            });
        }
        if requested_height(id).is_some() {
            return Ok(CachedLeaf::None);
        }

        // A hash does not tell the height, so the requested leaf may be below any leaf we have.
        let height = self.metrics.db_read(self.db.block_height()).await?;
        let Some(newest) = height.checked_sub(1) else {
            return Ok(CachedLeaf::None);
        };
        let newest = LeafId::Number(newest as usize);
        let leaf = self
            .metrics
            .db_read(self.db.leaf_upper_bound(newest))
            .await?;
        Ok(leaf.map_or(CachedLeaf::None, CachedLeaf::Trusted))
    }

    /// Fetches leaves in range [start_height, end_height)
    pub async fn fetch_leaves_in_range(
        &self,
        start_height: usize,
        end_height: usize,
    ) -> Result<Vec<LeafQueryData<SeqTypes>>> {
        self.fetch_leaves_in_range_with(start_height, end_height, CacheLeaves::Yes)
            .await
    }

    /// [`fetch_leaves_in_range`](Self::fetch_leaves_in_range) for a caller that needs each leaf
    /// once, such as the state loop replaying history.
    ///
    /// Only the proven last leaf goes into the cache. Writing the others costs one transaction per
    /// leaf, more than fetching the whole range, and a range longer than the cache would evict
    /// every leaf other callers keep there as anchors.
    pub async fn fetch_leaves_in_range_uncached(
        &self,
        start_height: usize,
        end_height: usize,
    ) -> Result<Vec<LeafQueryData<SeqTypes>>> {
        self.fetch_leaves_in_range_with(start_height, end_height, CacheLeaves::No)
            .await
    }

    async fn fetch_leaves_in_range_with(
        &self,
        start_height: usize,
        end_height: usize,
        cache: CacheLeaves,
    ) -> Result<Vec<LeafQueryData<SeqTypes>>> {
        ensure!(
            start_height < end_height,
            "invalid range: start must be < end"
        );

        // first try to fetch all the leaves from the local database
        let leaves = self
            .metrics
            .db_read(
                self.db
                    .get_leaves_in_range(start_height as u32, end_height as u32),
            )
            .await?;

        if leaves.len() == end_height - start_height {
            // we have all the leaves in the range
            return Ok(leaves);
        }

        // Fetch the last leaf in the range as our known finalized anchor point
        let known_end_leaf = self.fetch_leaf(LeafId::Number(end_height - 1)).await?;
        if end_height - start_height == 1 {
            return Ok(vec![known_end_leaf]);
        }

        // at this point, we know the end leaf is valid and is finalized
        // now we need to fetch all leaves from start to end - 1 from the server
        let leaves = self
            .fetch_leaves_in_range_from_server(
                start_height,
                end_height - 1,
                known_end_leaf.leaf(),
                cache,
            )
            .await
            // add the known end leaf to the result
            .map(|mut leaves| {
                leaves.push(known_end_leaf);
                leaves
            })?;
        Ok(leaves)
    }

    /// Fetches headers in range [start_height, end_height)
    pub async fn fetch_headers_in_range(
        &self,
        start_height: usize,
        end_height: usize,
    ) -> Result<Vec<Header>> {
        ensure!(
            start_height < end_height,
            "invalid range: start must be < end"
        );

        // Reuse the verified leaf path to guarantee header correctness.
        let leaves = self.fetch_leaves_in_range(start_height, end_height).await?;
        Ok(leaves
            .into_iter()
            .map(|leaf| leaf.header().clone())
            .collect())
    }

    /// Fetch and verify the [`Certificate2`] at the given block height.
    ///
    /// Returns `Ok(None)` if the server reports that no cert2 exists at this height.
    ///
    /// Verification checks the block number, that the block is at least `NEW_PROTOCOL_VERSION`,
    /// the epoch of that height and the quorum's signature. It does not compare `cert2.data.leaf_commit` with the leaf at this height, so
    /// it relies on that epoch's quorum never certifying two leaves at one height.
    pub async fn fetch_certificate2(&self, height: u64) -> Result<Option<Certificate2<SeqTypes>>> {
        let Some(cert2) = self.server.cert2(height).await? else {
            return Ok(None);
        };
        let header = self
            .fetch_header(BlockId::Number(height as usize))
            .await
            .context("fetching header to determine cert2 version")?;
        self.verify_certificate2(cert2, &header).await.map(Some)
    }

    /// [`fetch_certificate2`](Self::fetch_certificate2) for a caller that already holds the
    /// verified header of the block, which saves fetching it again.
    ///
    /// As there, `cert2.data.leaf_commit` is not compared with the leaf at this height.
    pub async fn fetch_certificate2_for_header(
        &self,
        header: &Header,
    ) -> Result<Option<Certificate2<SeqTypes>>> {
        let Some(cert2) = self.server.cert2(header.height()).await? else {
            return Ok(None);
        };
        self.verify_certificate2(cert2, header).await.map(Some)
    }

    async fn verify_certificate2(
        &self,
        cert2: Certificate2<SeqTypes>,
        header: &Header,
    ) -> Result<Certificate2<SeqTypes>> {
        if cert2.data.block_number != header.height() {
            return Err(self.verification_failure(anyhow!(
                "cert2 block number {} does not match requested height {}",
                cert2.data.block_number,
                header.height(),
            )));
        }
        if header.version() < NEW_PROTOCOL_VERSION {
            return Err(self.verification_failure(anyhow!(
                "cert2 for block {} at version {}, before the new protocol",
                header.height(),
                header.version(),
            )));
        }
        // `cert2.data.epoch` is chosen by the server. Derive the epoch from the verified height
        // instead, so a quorum of another epoch's stake table (e.g. keys that have since left)
        // cannot finalize this block. `LeafProof::verify` checks the same.
        let epoch = EpochNumber::new(epoch_from_block_number(header.height(), self.epoch_height));
        if cert2.data.epoch != epoch {
            return Err(self.verification_failure(anyhow!(
                "cert2 epoch {} does not match the epoch {epoch} of height {}",
                cert2.data.epoch,
                header.height(),
            )));
        }
        let quorum = StakeTableQuorum::new((epoch, self), self.epoch_height);
        quorum
            .verify_cert2(&cert2, header.version())
            .await
            .context("verifying cert2 signature")
            .map_err(|err| self.verification_failure(err))?;
        Ok(cert2)
    }

    /// Fetches leaves from the server in range [start_height, end_height) and verifies them by
    /// walking backwards from the known finalized leaf, ensuring each leaf's hash matches the
    /// parent commitment of the subsequent leaf.
    async fn fetch_leaves_in_range_from_server(
        &self,
        start_height: usize,
        end_height: usize,
        known_finalized: &Leaf2,
        cache: CacheLeaves,
    ) -> Result<Vec<LeafQueryData<SeqTypes>>> {
        // we will fetch all the leaves till the known finalized leaf
        self.server
            .get_verified(
                // `get_leaves_in_range` is exclusive of the end height
                // which we dont need because we already know the end leaf
                |server| server.get_leaves_in_range(start_height, end_height),
                |leaves| async move {
                    ensure!(
                        leaves.len() == end_height.saturating_sub(start_height),
                        "server returned {} leaves for range [{}, {})",
                        leaves.len(),
                        start_height,
                        end_height
                    );

                    self.verify_leaf_chain(&leaves, known_finalized, cache)
                        .await?;
                    Ok(leaves)
                },
            )
            .await
    }

    /// Verify unproven leaves by chaining them to a leaf already known to be finalized.
    ///
    /// `leaves` must be consecutive and end just below `known_finalized`, which the caller has
    /// verified. Each leaf is then pinned by the parent commitment of the one above it, so the
    /// whole run inherits the anchor's finality without a proof of its own. Where that commitment
    /// rests on signatures, the headers are checked by hashes as well.
    async fn verify_leaf_chain(
        &self,
        leaves: &[LeafQueryData<SeqTypes>],
        known_finalized: &Leaf2,
        cache: CacheLeaves,
    ) -> Result<()> {
        let mut expected_parent = known_finalized.parent_commitment();
        for leaf in leaves.iter().rev() {
            let leaf_hash = leaf.hash();
            if leaf_hash != expected_parent {
                return Err(self.verification_failure(anyhow!(
                    "leaf hash mismatch: expected parent hash {:?}, got leaf hash {:?}",
                    expected_parent,
                    leaf_hash
                )));
            }
            expected_parent = leaf.leaf().parent_commitment();
        }
        self.check_unbound_headers(leaves, known_finalized)
            .await
            .map_err(|err| self.verification_failure(err))?;

        if cache == CacheLeaves::No {
            return Ok(());
        }
        for leaf in leaves {
            self.cache_leaf(leaf).await;
        }

        Ok(())
    }

    /// Check the headers of those `leaves` that no header commits to, by the block Merkle root above
    /// them.
    ///
    /// Before 0.8, a header does not commit to the parent leaf. The parent commitment in
    /// `known_finalized` may then rest on signatures only, and old keys could have signed another
    /// chain below it. Its header does commit to all headers below.
    async fn check_unbound_headers(
        &self,
        leaves: &[LeafQueryData<SeqTypes>],
        known_finalized: &Leaf2,
    ) -> Result<()> {
        // Go from the top down: what a lower header commits to counts only once that header is bound.
        let mut child = known_finalized;
        let mut unbound = leaves;
        while commits_to_parent_leaf(child)
            && let Some((leaf, below)) = unbound.split_last()
        {
            check_header_names_parent(child)?;
            child = leaf.leaf();
            unbound = below;
        }
        let Some(first) = unbound.first() else {
            return Ok(());
        };

        let mut tree = self
            .fetch_block_merkle_tree(first.header())
            .await
            .context(Unavailable("the block Merkle tree below the leaves"))?;
        tree.extend(unbound.iter().map(|leaf| leaf.block_hash()))?;
        ensure!(
            tree.commitment() == child.block_header().block_merkle_tree_root(),
            "headers from {} on do not match the block Merkle root of leaf {}",
            first.height(),
            child.height()
        );
        Ok(())
    }

    /// Fetch the block Merkle tree of the headers before `header`, as `header` itself commits to it.
    async fn fetch_block_merkle_tree(&self, header: &Header) -> Result<BlockMerkleTree> {
        let height = header.height();
        let root = header.block_merkle_tree_root();
        let Some(last) = height.checked_sub(1) else {
            return Ok(BlockMerkleTree::new(BLOCK_MERKLE_TREE_HEIGHT));
        };
        self.server
            .get_verified(
                |server| server.header_proof(height, BlockId::Number(last as usize)),
                |proof| async move {
                    proof
                        .into_tree(root)
                        .map_err(|err| self.verification_failure(err))
                },
            )
            .await
    }

    /// Cache a verified leaf for later requests. A failure is no more than a warning: the caller has
    /// the leaf.
    async fn cache_leaf(&self, leaf: &LeafQueryData<SeqTypes>) {
        if let Err(err) = self
            .metrics
            .db_write(self.db.insert_leaf(leaf.clone()))
            .await
        {
            tracing::warn!("failed to cache leaf at height {}: {err:#}", leaf.height());
        }
    }

    /// Fetch and verify the leaves in a set of height ranges.
    ///
    /// The bulk of the leaves come from one ranges request, which is what a fragmented set of
    /// heights is worth batching for. Verification is still per contiguous run: each run needs one
    /// leaf whose finality is proven, and the rest of the run chains to it. A run of a single
    /// height is therefore just a proof fetch, with nothing left for the ranges request to carry.
    pub async fn fetch_leaves_for_ranges(
        &self,
        ranges: &[Range<u64>],
    ) -> Result<Vec<LeafQueryData<SeqTypes>>> {
        ensure!(
            ranges.iter().all(|range| range.start < range.end)
                && ranges.is_sorted_by(|a, b| a.end <= b.start),
            "each range must be non-empty, and the ranges ascending and disjoint"
        );

        // Fetching the whole span needs one finality proof, where fetching the runs separately
        // needs one each, and a proof costs about what a hundred leaves cost. So take the span
        // when the gaps are small: at most a few leaves wasted per leaf wanted, and no wider than
        // the leaf range endpoint serves in one request.
        if let (Some(lo), Some(hi)) = (
            ranges.iter().map(|range| range.start).min(),
            ranges.iter().map(|range| range.end).max(),
        ) {
            let wanted: u64 = ranges.iter().map(|range| range.end - range.start).sum();
            let span = hi - lo;
            // hotshot-query-service's default small-object range limit, which the zkVM build
            // cannot import; test_fetch_leaves_for_ranges pins the two together. Should they
            // drift anyway, the server rejects the span and the fetch falls back to per-run.
            let limit = 500;
            if span <= limit && span <= wanted * 4 {
                match self.fetch_leaves_in_range(lo as usize, hi as usize).await {
                    Ok(leaves) => {
                        return Ok(leaves
                            .into_iter()
                            .filter(|leaf| {
                                ranges.iter().any(|range| range.contains(&leaf.height()))
                            })
                            .collect());
                    },
                    // The span is an optimization over the runs, not the only way to get them,
                    // so a failed span costs the shortcut, never the call: the per-run path below
                    // fetches and verifies the same heights independently.
                    Err(err) => {
                        tracing::info!(
                            err = %format_args!("{err:#}"),
                            lo,
                            hi,
                            "span fetch failed, fetching each run instead"
                        );
                    },
                }
            }
        }

        // The anchors are proven finalized on their own, and pin the rest of the runs.
        let mut anchors = vec![];
        for range in ranges {
            let anchor = LeafId::Number(range.end as usize - 1);
            anchors.push(self.fetch_leaf(anchor).await?);
        }

        // Only runs with something below their anchor have bulk to fetch.
        let bulk = ranges
            .iter()
            .filter(|range| range.end - range.start > 1)
            .map(|range| range.start..range.end - 1)
            .collect::<Vec<_>>();
        if bulk.is_empty() {
            return Ok(anchors);
        }
        let runs = self
            .server
            .get_verified(
                |server| server.get_leaves_for_ranges(&bulk),
                |leaves| self.verify_runs(ranges, &anchors, leaves),
            )
            .await;
        match runs {
            Ok(leaves) => Ok(leaves),
            Err(err) => {
                // A peer that predates the ranges endpoint answers it with an error, so
                // propagating here would wedge catchup until an upstream is upgraded. The
                // range fetch uses only endpoints every release serves.
                tracing::info!(
                    err = %format_args!("{err:#}"),
                    "leaf ranges fetch failed, fetching each range instead"
                );
                let mut leaves = vec![];
                for range in ranges {
                    leaves.extend(
                        self.fetch_leaves_in_range(range.start as usize, range.end as usize)
                            .await?,
                    );
                }
                Ok(leaves)
            },
        }
    }

    /// Verify the `fetched` leaves as contiguous runs, each up to its anchor, and return all of them
    /// with the anchors.
    async fn verify_runs(
        &self,
        ranges: &[Range<u64>],
        anchors: &[LeafQueryData<SeqTypes>],
        fetched: Vec<LeafQueryData<SeqTypes>>,
    ) -> Result<Vec<LeafQueryData<SeqTypes>>> {
        let mut fetched = fetched
            .into_iter()
            .map(|leaf| (leaf.height(), leaf))
            .collect::<HashMap<_, _>>();
        let mut leaves = vec![];
        for (range, anchor) in ranges.iter().zip(anchors) {
            let mut run = vec![];
            for height in range.start..range.end - 1 {
                let leaf = match fetched.remove(&height) {
                    Some(leaf) => leaf,
                    None => self.fetch_leaf(LeafId::Number(height as usize)).await?,
                };
                run.push(leaf);
            }
            self.verify_leaf_chain(&run, anchor.leaf(), CacheLeaves::Yes)
                .await?;
            leaves.extend(run);
            leaves.push(anchor.clone());
        }
        Ok(leaves)
    }

    /// Fetch and verify the requested header.
    pub async fn fetch_header(&self, id: BlockId<SeqTypes>) -> Result<Header> {
        self.fetch_header_with_quorum(id, |epoch| {
            StakeTableQuorum::new((epoch, self), self.epoch_height)
        })
        .await
    }

    async fn fetch_header_with_quorum<Q>(
        &self,
        id: BlockId<SeqTypes>,
        quorum: impl Send + Sync + Fn(EpochNumber) -> Q,
    ) -> Result<Header>
    where
        Q: Send + Quorum,
    {
        let trusted = match self.cached_leaf(id).await? {
            CachedLeaf::Requested(leaf) => return Ok(leaf.header().clone()),
            CachedLeaf::Trusted(leaf) => leaf,
            CachedLeaf::None => {
                // We have neither the requested header nor an upper bound for it. All we can do is
                // fetch the corresponding leaf from the server (verifying a leaf proof) and then
                // extract the header from there.
                let leaf = self.fetch_leaf_from_server(id, None, quorum).await?;
                return Ok(leaf.header().clone());
            },
        };

        // The trusted leaf's block Merkle root covers every header below it.
        let err = match self.fetch_header_under(id, trusted.leaf()).await {
            Ok(header) => return Ok(header),
            Err(err) => err,
        };

        // A leaf proof is no way around the trusted leaf. It serves a header that is not below that
        // leaf, and a server that has no Merkle state for it yet but has the leaves between.
        tracing::info!(
            %id,
            root = trusted.height(),
            err = %format_args!("{err:#}"),
            "no header proof, fetching a leaf proof instead"
        );
        let leaf = self
            .fetch_leaf_from_server(id, Some(trusted.leaf()), quorum)
            .await
            .with_context(|| format!("header proof also failed: {err:#}"))?;
        Ok(leaf.header().clone())
    }

    /// Fetch the requested header, proven under the block Merkle root of `trusted`.
    async fn fetch_header_under(&self, id: BlockId<SeqTypes>, trusted: &Leaf2) -> Result<Header> {
        let root = trusted.block_header().block_merkle_tree_root();
        self.server
            .get_verified(
                |server| server.header_proof(trusted.height(), id),
                |proof| async move {
                    verify_header_proof(proof, root, id)
                        .map_err(|err| self.verification_failure(err))
                },
            )
            .await
    }

    /// Fetch and verify the requested payload.
    pub async fn fetch_payload(&self, id: BlockId<SeqTypes>) -> Result<PayloadQueryData<SeqTypes>> {
        Ok(self.fetch_block(id).await?.into())
    }

    /// Fetch and verify the full payload with the requested header.
    pub async fn fetch_payload_for_header(
        &self,
        header: Header,
    ) -> Result<PayloadQueryData<SeqTypes>> {
        Ok(self.fetch_block_for_header(header).await?.into())
    }

    /// Fetch and verify the requested block.
    pub async fn fetch_block(&self, id: BlockId<SeqTypes>) -> Result<BlockQueryData<SeqTypes>> {
        Ok(self.fetch_block_and_vid_common(id).await?.0)
    }

    /// Fetch and verify the full block with the requested header.
    pub async fn fetch_block_for_header(&self, header: Header) -> Result<BlockQueryData<SeqTypes>> {
        Ok(self.fetch_block_and_vid_common_for_header(header).await?.0)
    }

    /// Fetch and verify the VID common data for the requested block.
    pub async fn fetch_vid_common(
        &self,
        id: BlockId<SeqTypes>,
    ) -> Result<VidCommonQueryData<SeqTypes>> {
        Ok(self.fetch_block_and_vid_common(id).await?.1)
    }

    /// Fetch and verify the VID common data for the requested header.
    pub async fn fetch_vid_common_for_header(
        &self,
        header: Header,
    ) -> Result<VidCommonQueryData<SeqTypes>> {
        Ok(self.fetch_block_and_vid_common_for_header(header).await?.1)
    }

    /// Fetch and verify the requested payload and the associated VID common data.
    pub async fn fetch_block_and_vid_common(
        &self,
        id: BlockId<SeqTypes>,
    ) -> Result<(BlockQueryData<SeqTypes>, VidCommonQueryData<SeqTypes>)> {
        let header = self.fetch_header(id).await?;
        self.fetch_block_and_vid_common_for_header(header).await
    }

    /// Fetch and verify the payload corresponding to `header`, and the associated VID common data.
    pub async fn fetch_block_and_vid_common_for_header(
        &self,
        header: Header,
    ) -> Result<(BlockQueryData<SeqTypes>, VidCommonQueryData<SeqTypes>)> {
        let requested = &header;
        let (payload, vid_common) = self
            .server
            .get_verified(
                |server| server.payload_proof(requested.height()),
                |proof| async move {
                    proof
                        .verify_with_vid_common(requested)
                        .map_err(|err| self.verification_failure(err))
                },
            )
            .await?;
        Ok((
            BlockQueryData::new(header.clone(), payload),
            VidCommonQueryData::new(header, vid_common),
        ))
    }

    /// Fetch and verify the blocks in the height range `[start, end)`.
    pub async fn fetch_blocks_in_range(
        &self,
        start: usize,
        end: usize,
    ) -> Result<Vec<BlockQueryData<SeqTypes>>> {
        let res = self
            .fetch_blocks_and_vid_common_in_range(start, end)
            .await?;
        Ok(res.into_iter().map(|(block, _)| block).collect())
    }

    /// Fetch and verify the VID common data for blocks in the height range `[start, end)`.
    pub async fn fetch_vid_common_in_range(
        &self,
        start: usize,
        end: usize,
    ) -> Result<Vec<VidCommonQueryData<SeqTypes>>> {
        let res = self
            .fetch_blocks_and_vid_common_in_range(start, end)
            .await?;
        Ok(res.into_iter().map(|(_, vid)| vid).collect())
    }

    /// Fetch and verify the blocks and VID common data in the height range `[start, end)`.
    pub async fn fetch_blocks_and_vid_common_in_range(
        &self,
        start: usize,
        end: usize,
    ) -> Result<Vec<(BlockQueryData<SeqTypes>, VidCommonQueryData<SeqTypes>)>> {
        let (headers, proofs) = try_join(
            self.fetch_headers_in_range(start, end),
            self.server
                .payload_proofs_in_range(start as u64, end as u64),
        )
        .await?;
        let range = start as u64..end as u64;
        self.verify_payloads(slice::from_ref(&range), &headers, proofs)
            .await
    }

    /// Verify the payload `proofs` for the `headers` of `ranges`, or else fetch better ones.
    ///
    /// The proofs were fetched along with the headers, so the first answer was taken before anything
    /// could check it. If it is bad, each peer is asked again until one has proofs that verify.
    async fn verify_payloads(
        &self,
        ranges: &[Range<u64>],
        mut headers: &[Header],
        proofs: Vec<PayloadProof>,
    ) -> Result<Vec<(BlockQueryData<SeqTypes>, VidCommonQueryData<SeqTypes>)>> {
        match verify_payload_proofs(headers, proofs) {
            Ok(blocks) => return Ok(blocks),
            Err(err) => tracing::info!(
                ?ranges,
                err = %format_args!("{err:#}"),
                "payload proofs failed verification, fetching each range again"
            ),
        }

        let mut blocks = vec![];
        for range in ranges {
            let (run, rest) = headers.split_at((range.end - range.start) as usize);
            headers = rest;
            let run = self
                .server
                .get_verified(
                    |server| server.payload_proofs_in_range(range.start, range.end),
                    |proofs| async move {
                        verify_payload_proofs(run, proofs)
                            .map_err(|err| self.verification_failure(err))
                    },
                )
                .await?;
            blocks.extend(run);
        }
        Ok(blocks)
    }

    /// Fetch and verify the blocks and VID common data for a set of height ranges.
    ///
    /// One request for the proofs covering every range, rather than one per range. Each proof is
    /// still verified against its own header, so batching changes only how they arrive.
    pub async fn fetch_blocks_and_vid_common_for_ranges(
        &self,
        ranges: &[Range<u64>],
    ) -> Result<Vec<(BlockQueryData<SeqTypes>, VidCommonQueryData<SeqTypes>)>> {
        let proofs = async {
            match self.server.payload_proofs_for_ranges(ranges).await {
                Ok(proofs) => Ok(proofs),
                Err(err) => {
                    // Same fallback as the leaf ranges request, on the range endpoint every release serves.
                    tracing::info!(
                        err = %format_args!("{err:#}"),
                        "payload proof ranges fetch failed, fetching each range instead"
                    );
                    let mut proofs = vec![];
                    for range in ranges {
                        proofs.extend(
                            self.server
                                .payload_proofs_in_range(range.start, range.end)
                                .await?,
                        );
                    }
                    Ok(proofs)
                },
            }
        };
        let (leaves, proofs) = try_join(self.fetch_leaves_for_ranges(ranges), proofs).await?;
        let headers = leaves
            .iter()
            .map(|leaf| leaf.header().clone())
            .collect::<Vec<_>>();
        self.verify_payloads(ranges, &headers, proofs).await
    }

    /// Fetch and verify the transactions in the given namespace of the requested block.
    pub async fn fetch_namespace(
        &self,
        id: BlockId<SeqTypes>,
        namespace: NamespaceId,
    ) -> Result<Vec<Transaction>> {
        let header = self.fetch_header(id).await?;
        self.fetch_namespace_for_header(&header, namespace).await
    }

    /// Fetch and verify the transactions in the given namespace of the requested header.
    pub async fn fetch_namespace_for_header(
        &self,
        header: &Header,
        namespace: NamespaceId,
    ) -> Result<Vec<Transaction>> {
        self.server
            .get_verified(
                |server| server.namespace_proof(header.height(), namespace),
                |proof| async move {
                    proof
                        .verify(header, namespace)
                        .map_err(|err| self.verification_failure(err))
                },
            )
            .await
    }

    /// Fetch and verify the transactions in the given namespace of blocks in the range
    /// `[start_height, end_height)`.
    pub async fn fetch_namespaces_in_range(
        &self,
        start_height: usize,
        end_height: usize,
        namespace: NamespaceId,
    ) -> Result<Vec<Vec<Transaction>>> {
        let headers = self
            .fetch_headers_in_range(start_height, end_height)
            .await?;
        let headers = &headers;
        self.server
            .get_verified(
                |server| {
                    server.namespace_proofs_in_range(
                        start_height as u64,
                        end_height as u64,
                        namespace,
                    )
                },
                |proofs| async move {
                    verify_namespace_proofs(headers, proofs, namespace)
                        .map_err(|err| self.verification_failure(err))
                },
            )
            .await
    }

    /// Fetch and verify the transactions in the given namespaces of blocks in the range
    /// `[start_height, end_height)`.
    ///
    /// For each block, the result maps a namespace ID to its verified transactions, including only
    /// those requested namespaces that are actually present in that block.
    pub async fn fetch_all_namespaces_in_range(
        &self,
        start_height: usize,
        end_height: usize,
        namespaces: &[NamespaceId],
    ) -> Result<Vec<HashMap<NamespaceId, Vec<Transaction>>>> {
        let headers = self
            .fetch_headers_in_range(start_height, end_height)
            .await?;
        let headers = &headers;
        self.server
            .get_verified(
                |server| {
                    server.namespaces_proofs_in_range(
                        start_height as u64,
                        end_height as u64,
                        namespaces,
                    )
                },
                |proofs| async move {
                    verify_namespaces_proofs(headers, proofs, namespaces)
                        .map_err(|err| self.verification_failure(err))
                },
            )
            .await
    }

    /// Fetch and verify the stake table for the requested epoch.
    pub async fn quorum_for_epoch(&self, epoch: EpochNumber) -> Result<Arc<StakeTable>> {
        let quorum = self.load_quorum_for_epoch(epoch).await?;
        self.metrics.stake_table_verified(epoch);
        Ok(quorum)
    }

    async fn load_quorum_for_epoch(&self, epoch: EpochNumber) -> Result<Arc<StakeTable>> {
        if epoch < self.first_epoch_with_dynamic_stake_table {
            return Ok(self.genesis_stake_table.clone());
        }

        // Check cache for the desired stake table.
        {
            let cache = self.stake_tables.read().await;
            if let Some(stake_table) = cache.get(&epoch) {
                tracing::debug!(%epoch, "found stake table in cache");
                return Ok(stake_table.clone());
            }
        }

        // Look up an earlier stake table we can catch up from, in cache or DB.
        //
        // `epoch_root_protocol_version` is the version of the snapshot root header (root in epoch
        // `k-2` for the epoch `k` we are computing). On DB load we seed it from the stored
        // `next_snapshot_version` of `lower_bound`, which is the snapshot for `lower_bound + 1`
        // (= iter 1's target). On genesis we fetch the root at `first_dynamic - 2` (signed by
        // the genesis stake table) and use its version.
        let (lower_bound, mut stake_table, mut prev_quorum, mut epoch_root_protocol_version) =
            if let Some((lower_bound, stake_table, stored_version, next_stored_version)) = self
                .metrics
                .db_read(self.db.stake_table_lower_bound(epoch))
                .await?
            {
                if lower_bound == epoch {
                    tracing::debug!(%epoch, "found stake table in database");
                    let quorum = stake_table_state_to_quorum(&stake_table, stored_version)?;
                    return Ok(self.cache_stake_table(epoch, Arc::new(quorum)).await);
                }

                let quorum = stake_table_state_to_quorum(&stake_table, stored_version)?;
                (
                    lower_bound,
                    stake_table,
                    Arc::new(quorum),
                    next_stored_version,
                )
            } else {
                // We don't have any stake table earlier than `epoch` as a starting point, so we must
                // start from the genesis state.
                let bootstrap_epoch = (*self.first_epoch_with_dynamic_stake_table)
                    .checked_sub(2)
                    .context(
                        "first_epoch_with_dynamic_stake_table must be >= 2 for genesis catchup",
                    )?;
                let bootstrap_height = root_block_in_epoch(bootstrap_epoch, self.epoch_height);
                let bootstrap_quorum = (
                    self.genesis_stake_table.clone(),
                    self.genesis_stake_table.clone(),
                );
                let bootstrap_root = self
                    .fetch_header_with_quorum(
                        BlockId::Number(bootstrap_height as usize),
                        move |_epoch| {
                            StakeTableQuorum::new(bootstrap_quorum.clone(), self.epoch_height)
                        },
                    )
                    .await
                    .context("fetching snapshot root header for genesis catchup")?;
                (
                    self.first_epoch_with_dynamic_stake_table - 1,
                    StakeTableState::default(),
                    self.genesis_stake_table.clone(),
                    bootstrap_root.version(),
                )
            };
        tracing::info!(from = %lower_bound, to = %epoch, "performing stake table catchup");
        let mut catchup = self.metrics.start_catchup(*epoch - *lower_bound);

        // Replay one epoch at a time from the lower bound stake table to the requested epoch.
        for epoch in *lower_bound + 1..=*epoch {
            let (next_stake_table, next_quorum, root_version) = self
                .fetch_next_stake_table(
                    epoch,
                    &stake_table,
                    &prev_quorum,
                    epoch_root_protocol_version,
                )
                .await?;
            stake_table = next_stake_table;

            // Cache the reconstructed stake table in the database. We store
            // `epoch_root_protocol_version` (snapshot for this epoch, used by cache hits) and
            // `root_version` (snapshot for `epoch + 1`, used to seed iter 1 of a future catchup
            // that resumes from this row).
            if let Err(err) = self
                .metrics
                .db_write(self.db.insert_stake_table(
                    EpochNumber::new(epoch),
                    &stake_table,
                    epoch_root_protocol_version,
                    root_version,
                ))
                .await
            {
                // If this fails, we can continue with the stake table that we have in memory right
                // now, so this is just a warning.
                tracing::warn!(epoch, "failed to cache stake table: {err:#}");
            }

            tracing::info!(epoch, "finished stake table catchup for epoch");
            catchup.epoch_done();
            self.metrics.stake_table_verified(EpochNumber::new(epoch));
            prev_quorum = next_quorum;
            epoch_root_protocol_version = root_version;
        }

        Ok(self.cache_stake_table(epoch, prev_quorum).await)
    }

    /// Fetch the events of `epoch`, and replay them on the stake table of the epoch before.
    ///
    /// Returns the stake table of `epoch`, its quorum, and the version of the root header it was
    /// checked against.
    async fn fetch_next_stake_table(
        &self,
        epoch: u64,
        prev: &StakeTableState,
        prev_quorum: &Arc<StakeTable>,
        epoch_root_protocol_version: Version,
    ) -> Result<(StakeTableState, Arc<StakeTable>, Version)> {
        self.server
            .get_verified(
                |server| server.stake_table_events(EpochNumber::new(epoch)),
                |events| {
                    self.replay_stake_table_events(
                        epoch,
                        events,
                        prev.clone(),
                        prev_quorum.clone(),
                        epoch_root_protocol_version,
                    )
                },
            )
            .await
    }

    async fn replay_stake_table_events(
        &self,
        epoch: u64,
        events: Vec<StakeTableEvent>,
        mut stake_table: StakeTableState,
        prev_quorum: Arc<StakeTable>,
        epoch_root_protocol_version: Version,
    ) -> Result<(StakeTableState, Arc<StakeTable>, Version)> {
        let num_events = events.len();
        tracing::debug!(epoch, num_events, "reconstruct stake table");
        for event in events {
            tracing::debug!(epoch, ?event, "replay event");
            if let Err(err) = stake_table.apply_event(event).context("applying event")? {
                tracing::warn!("allowed error in event: {err:#}");
            }
        }

        let next_quorum = Arc::new(stake_table_state_to_quorum(
            &stake_table,
            epoch_root_protocol_version,
        )?);

        let root_height = root_block_in_epoch(epoch - 1, self.epoch_height);
        let root = {
            let quorums = (prev_quorum, next_quorum.clone());
            self.fetch_header_with_quorum(BlockId::Number(root_height as usize), move |_epoch| {
                StakeTableQuorum::new(quorums.clone(), self.epoch_height)
            })
            .await
            .context(format!("fetching epoch root for {epoch}"))?
        };
        if let Some(hash) = root.next_stake_table_hash() {
            if hash != stake_table.commit() {
                return Err(self.verification_failure(anyhow!(
                    "epoch {epoch} root {root_height} stake table hash {hash} does not match \
                     reconstructed hash {}",
                    stake_table.commit(),
                )));
            }
        } else if self.decaf() && root.version() < DrbAndHeaderUpgradeVersion::VERSION {
            // Decaf briefly ran a version of PoS where epoch root headers did not contain the
            // hash of the expected stake table, and so we can not verify that we computed the
            // correct stake table. Since this applies only to Decaf, which is a testnet, it is
            // acceptable to trust that the server supplied the correct events in this case.
            tracing::debug!(
                ?epoch,
                root_height,
                computed_hash = %stake_table.commit(),
                "trusting stake table prior to DRB upgrade on Decaf",
            );
        } else {
            return Err(self.verification_failure(anyhow!(
                "epoch {epoch} root {root_height} does not have next stake table hash"
            )));
        }

        Ok((stake_table, next_quorum, root.version()))
    }

    /// Fetch and verify the requested leaf.
    ///
    /// `trusted` is a leaf we already trust, if we have one that the requested leaf may be below.
    /// See [`verify_leaf_proof`](Self::verify_leaf_proof) for what it asks of the proof.
    fn fetch_leaf_from_server<'a, 'b, Q>(
        &'a self,
        id: impl Send + Into<LeafRequest> + 'a,
        trusted: Option<&'b Leaf2>,
        make_quorum: impl 'a + Send + Sync + Fn(EpochNumber) -> Q,
    ) -> impl 'b + Send + Future<Output = Result<LeafQueryData<SeqTypes>>>
    where
        'a: 'b,
        Q: Send + Quorum,
    {
        async move {
            let id = id.into();
            if requested_height(id) == Some(0) {
                return self
                    .fetch_genesis_leaf_from_server(trusted, make_quorum)
                    .await;
            }
            self.fetch_proven_leaf_from_server(id, trusted, make_quorum)
                .await
        }
    }

    /// The genesis QC is unsigned, so the genesis leaf is proven through its child instead.
    async fn fetch_genesis_leaf_from_server<Q>(
        &self,
        trusted: Option<&Leaf2>,
        make_quorum: impl Send + Sync + Fn(EpochNumber) -> Q,
    ) -> Result<LeafQueryData<SeqTypes>>
    where
        Q: Send + Quorum,
    {
        let fetched;
        let child = match trusted {
            Some(trusted) if trusted.height() == 1 => trusted,
            _ => {
                fetched = self
                    .fetch_proven_leaf_from_server(LeafId::Number(1), trusted, make_quorum)
                    .await?;
                fetched.leaf()
            },
        };
        let genesis = self
            .fetch_leaves_in_range_from_server(0, 1, child, CacheLeaves::Yes)
            .await?
            .remove(0);
        Ok(genesis)
    }

    fn fetch_proven_leaf_from_server<'a, 'b, Q>(
        &'a self,
        id: impl Send + Into<LeafRequest> + 'a,
        trusted: Option<&'b Leaf2>,
        make_quorum: impl 'a + Send + Sync + Fn(EpochNumber) -> Q,
    ) -> impl 'b + Send + Future<Output = Result<LeafQueryData<SeqTypes>>>
    where
        'a: 'b,
        Q: Send + Quorum,
    {
        async move {
            let id = id.into();
            let hint = trusted.and_then(|trusted| finalized_hint(trusted, id));
            let make_quorum = &make_quorum;
            let leaf = self
                .server
                .get_verified(
                    |server| server.leaf_proof(id, hint),
                    |proof| async move {
                        self.verify_requested_leaf(id, &proof, trusted, make_quorum)
                            .await
                            .map_err(|err| self.verification_failure(err))
                    },
                )
                .await?;

            self.cache_leaf(&leaf).await;
            Ok(leaf)
        }
    }

    async fn verify_requested_leaf<Q>(
        &self,
        id: LeafRequest,
        proof: &LeafProof,
        trusted: Option<&Leaf2>,
        make_quorum: impl Send + FnOnce(EpochNumber) -> Q,
    ) -> Result<LeafQueryData<SeqTypes>>
    where
        Q: Send + Quorum,
    {
        let leaf = self.verify_leaf_proof(proof, trusted, make_quorum).await?;

        // The server has given us a leaf and correctly proved it finalized, but we still need to
        // verify that it actually gave us the leaf we requested.
        ensure!(
            leaf_matches_id(&leaf, id),
            "server returned a valid leaf proof for the wrong leaf (requested leaf {id}, got leaf \
             {} with hash {})",
            leaf.height(),
            leaf.hash(),
        );
        check_header_names_parent(leaf.leaf())?;
        Ok(leaf)
    }

    /// Verify a leaf proof that the server chose, without letting it choose what the proof rests on.
    ///
    /// The keys of a past quorum may be in the wrong hands, so signatures are not enough for a leaf
    /// below `trusted`:
    /// * If the header after the leaf commits to it, hashes alone connect the leaf to `trusted`, and
    ///   we accept nothing else.
    /// * An older leaf has such a proof only for its header, which we require. The rest of the leaf
    ///   may then rest on signatures.
    async fn verify_leaf_proof<Q>(
        &self,
        proof: &LeafProof,
        trusted: Option<&Leaf2>,
        make_quorum: impl Send + FnOnce(EpochNumber) -> Q,
    ) -> Result<LeafQueryData<SeqTypes>>
    where
        Q: Send + Quorum,
    {
        let claimed = proof.leaves().first().context("empty leaf chain")?;
        // A lookup by hash can meet a leaf at the height of the one we trust. There is only one.
        if let Some(trusted) = trusted
            && trusted.height() == claimed.height()
        {
            ensure!(
                trusted.commit() == claimed.commit(),
                "server returned leaf {} at height {}, where we trust leaf {}",
                claimed.commit(),
                claimed.height(),
                trusted.commit()
            );
        }
        let trusted = trusted.filter(|trusted| trusted.height() > claimed.height());

        let Some(epoch) = proof.epoch(self.epoch_height)? else {
            let trusted = trusted.context(
                "server returned proof with assumption, but we have no finalized upper bound to \
                 verify assumption",
            )?;
            let leaf = proof
                .verify(LeafProofHint::<Q>::Assumption(trusted))
                .await?;
            // The proof starts from the parent hash in `trusted`. If that leaf is older too, only
            // its header is sure to rest on hashes.
            if !commits_to_parent_leaf(trusted) {
                self.check_header_under(leaf.header(), trusted).await?;
            }
            return Ok(leaf);
        };

        if let Some(trusted) = trusted {
            self.check_child_does_not_commit_to(claimed, trusted)
                .await?;
            self.check_header_under(claimed.block_header(), trusted)
                .await?;
        }
        let quorum = make_quorum(epoch);
        proof.verify(LeafProofHint::Quorum(&quorum)).await
    }

    /// Check that the header after `leaf` does not commit to its parent leaf, which leaves
    /// signatures as the only proof for `leaf`.
    async fn check_child_does_not_commit_to(&self, leaf: &Leaf2, trusted: &Leaf2) -> Result<()> {
        let height = leaf.height() + 1;
        // Versions never decrease along the chain, so usually one of the two leaves tells.
        let commits = commits_to_parent_leaf(trusted)
            && (commits_to_parent_leaf(leaf)
                || trusted.height() == height
                || self
                    .fetch_header_under(BlockId::Number(height as usize), trusted)
                    .await
                    .context(Unavailable("the header after the leaf"))?
                    .parent_leaf_commitment()
                    .is_some());
        ensure!(
            !commits,
            "server returned a signature proof for leaf {}, which has a proof relative to trusted \
             leaf {}",
            leaf.height(),
            trusted.height()
        );
        Ok(())
    }

    /// Check `header` against the one proven at its height under the block Merkle root of `trusted`.
    async fn check_header_under(&self, header: &Header, trusted: &Leaf2) -> Result<()> {
        let proven = self
            .fetch_header_under(BlockId::Number(header.height() as usize), trusted)
            .await
            .context(Unavailable("the header of the leaf"))?;
        ensure!(
            proven.commit() == header.commit(),
            "leaf {} has header {}, but the header under trusted leaf {} is {}",
            header.height(),
            header.commit(),
            trusted.height(),
            proven.commit()
        );
        Ok(())
    }

    async fn cache_stake_table(
        &self,
        epoch: EpochNumber,
        stake_table: Arc<StakeTable>,
    ) -> Arc<StakeTable> {
        let mut cache = self.stake_tables.write().await;

        // If inserting the new stake table would cause the cache to exceed its maximum size, first
        // delete an old stake table.
        if cache.len() >= self.opt.num_stake_tables_in_memory {
            // Always delete the _second oldest_ stake table. We want to keep the oldest around
            // because it is the hardest to catch up for if we need it again (we would have to go
            // all the way back to genesis). The second oldest is the least likely to be used again
            // after the oldest, while still being easy to replay if we do need it (because we can
            // just replay from the cached oldest).
            if let Some(&second_oldest_epoch) = cache.keys().nth(1) {
                cache.remove(&second_oldest_epoch);
            }
        }

        cache.entry(epoch).insert_entry(stake_table).get().clone()
    }

    fn decaf(&self) -> bool {
        self.chain_id == DECAF_CHAIN_ID
    }

    fn verification_failure(&self, err: anyhow::Error) -> anyhow::Error {
        if err.downcast_ref::<Unavailable>().is_none() {
            self.metrics.verification_failed();
        }
        err
    }
}

/// The quorum of the active validators selected from `state`, each named by its key of the
/// scheme of `protocol_version`.
///
/// Fails if their stakes together do not fit in 256 bits, or a validator has no key of that
/// scheme. The state may come from events a server sent, where each stake fits but nothing
/// bounds their sum, and the quorum's threshold is taken from the sum.
fn stake_table_state_to_quorum(
    state: &StakeTableState,
    protocol_version: Version,
) -> Result<StakeTable> {
    let vs = ValidatorSet::from_state(state, protocol_version)?;
    vs.active_validators()
        .values()
        .try_fold(U256::ZERO, |total, validator| {
            total.checked_add(validator.stake)
        })
        .context("total stake of the active validators overflows")?;
    let scheme = consensus_scheme(protocol_version);
    vs.active_validators()
        .values()
        .map(|validator| {
            let stake_key = validator.consensus_key(scheme).with_context(|| {
                format!("validator {:#x} has no {scheme:?} key", validator.account)
            })?;
            Ok(StakeTableEntry {
                stake_key,
                stake_amount: validator.stake,
            })
        })
        .collect()
}

/// What the cache has for a requested leaf.
enum CachedLeaf {
    Requested(LeafQueryData<SeqTypes>),
    /// Another leaf, which the requested leaf is below, or may be if it was requested by hash.
    Trusted(LeafQueryData<SeqTypes>),
    None,
}

/// Context for an error loading something that a response is verified against, which says nothing
/// about the response itself.
#[derive(Debug, derive_more::Display)]
#[display("loading {_0}")]
struct Unavailable(&'static str);

impl<P, S> StakeTablePair for (EpochNumber, &LightClient<P, S>)
where
    P: Storage,
    S: Client,
{
    async fn stake_table(&self) -> Result<Arc<StakeTable>> {
        self.1
            .quorum_for_epoch(self.0)
            .await
            .context(Unavailable("the stake table"))
    }

    async fn next_epoch_stake_table(&self) -> Result<Arc<StakeTable>> {
        self.1
            .quorum_for_epoch(self.0 + 1)
            .await
            .context(Unavailable("the stake table"))
    }
}

/// The height to name as finalized in a request for the leaf `id`, if the server can use it.
fn finalized_hint(trusted: &Leaf2, id: LeafRequest) -> Option<u64> {
    let useful = commits_to_parent_leaf(trusted)
        || requested_height(id).is_some_and(|height| {
            trusted.height().saturating_sub(height) <= MAX_FINALIZED_HINT_DISTANCE
        });
    useful.then_some(trusted.height())
}

/// Whether the header of `leaf` commits to the parent of `leaf`, as headers from 0.8 on do.
fn commits_to_parent_leaf(leaf: &Leaf2) -> bool {
    leaf.block_header().parent_leaf_commitment().is_some()
}

/// Check that the parent the header of `leaf` commits to, if any, is the parent of `leaf`.
///
/// Validators sign no other leaf, but a proof by signatures shows only what the holders of the keys
/// signed.
fn check_header_names_parent(leaf: &Leaf2) -> Result<()> {
    if let Some(parent) = leaf.block_header().parent_leaf_commitment() {
        ensure!(
            parent == leaf.parent_commitment(),
            "header {} commits to parent leaf {parent}, but its leaf extends {}",
            leaf.height(),
            leaf.parent_commitment()
        );
    }
    Ok(())
}

fn requested_height(id: LeafRequest) -> Option<u64> {
    match id {
        LeafRequest::Leaf(LeafId::Number(h)) | LeafRequest::Header(BlockId::Number(h)) => {
            Some(h as u64)
        },
        LeafRequest::Leaf(LeafId::Hash(_))
        | LeafRequest::Header(BlockId::Hash(_) | BlockId::PayloadHash(_)) => None,
    }
}

fn leaf_matches_id(leaf: &LeafQueryData<SeqTypes>, id: impl Into<LeafRequest>) -> bool {
    match id.into() {
        LeafRequest::Leaf(LeafId::Number(h)) | LeafRequest::Header(BlockId::Number(h)) => {
            (h as u64) == leaf.height()
        },
        LeafRequest::Leaf(LeafId::Hash(h)) => h == leaf.hash(),
        LeafRequest::Header(BlockId::Hash(h)) => h == leaf.block_hash(),
        LeafRequest::Header(BlockId::PayloadHash(h)) => h == leaf.payload_hash(),
    }
}

fn verify_header_proof(
    proof: HeaderProof,
    root: BlockMerkleCommitment,
    id: BlockId<SeqTypes>,
) -> Result<Header> {
    let header = proof.verify(root).context("invalid header proof")?;

    // The server has given us a header and correctly proved it finalized, but we still need to
    // verify that it actually gave us the header we requested.
    ensure!(
        header_matches_id(&header, id),
        "server returned a valid header proof for the wrong header (requested header {id}, got \
         header {} with hash {})",
        header.height(),
        header.commit(),
    );
    Ok(header)
}

fn verify_payload_proofs(
    headers: &[Header],
    proofs: Vec<PayloadProof>,
) -> Result<Vec<(BlockQueryData<SeqTypes>, VidCommonQueryData<SeqTypes>)>> {
    ensure!(
        headers.len() == proofs.len(),
        "server returned {} payload proofs for {} heights",
        proofs.len(),
        headers.len(),
    );
    headers
        .iter()
        .zip(proofs)
        .map(|(header, proof)| {
            let (payload, vid_common) = proof.verify_with_vid_common(header)?;
            Ok((
                BlockQueryData::new(header.clone(), payload),
                VidCommonQueryData::new(header.clone(), vid_common),
            ))
        })
        .collect()
}

fn verify_namespace_proofs(
    headers: &[Header],
    proofs: Vec<NamespaceProof>,
    namespace: NamespaceId,
) -> Result<Vec<Vec<Transaction>>> {
    ensure!(
        proofs.len() == headers.len(),
        "server returned wrong number of namespace proofs (expected {}, got {})",
        headers.len(),
        proofs.len()
    );
    proofs
        .into_iter()
        .zip(headers)
        .map(|(proof, header)| proof.verify(header, namespace))
        .collect()
}

fn verify_namespaces_proofs(
    headers: &[Header],
    proofs: Vec<HashMap<NamespaceId, NamespaceProof>>,
    namespaces: &[NamespaceId],
) -> Result<Vec<HashMap<NamespaceId, Vec<Transaction>>>> {
    ensure!(
        proofs.len() == headers.len(),
        "server returned wrong number of namespace proofs (expected {}, got {})",
        headers.len(),
        proofs.len()
    );
    proofs
        .into_iter()
        .zip(headers)
        .map(|(proofs, header)| {
            namespaces
                .iter()
                .filter(|namespace| header.ns_table().find_ns_id(namespace).is_some())
                .map(|&namespace| {
                    let proof = proofs.get(&namespace).with_context(|| {
                        format!(
                            "server returned no proof for namespace {namespace} in block {}",
                            header.height()
                        )
                    })?;
                    Ok((namespace, proof.verify(header, namespace)?))
                })
                .collect()
        })
        .collect()
}

fn header_matches_id(header: &Header, id: BlockId<SeqTypes>) -> bool {
    match id {
        BlockId::Number(n) => header.height() == (n as u64),
        BlockId::Hash(h) => header.commit() == h,
        BlockId::PayloadHash(h) => header.payload_commitment() == h,
    }
}

#[cfg(test)]
mod test {
    use std::collections::HashSet;

    use alloy::primitives::{Address, U256};
    use committable::Commitment;
    use espresso_types::{
        NsIndex, PrivKey, RegisteredValidatorMap, StakeTableState, ValidatorSet,
        v0_3::{AuthenticatedValidator, RegisteredValidator},
    };
    use hotshot_metrics::prometheus::PrometheusMetrics;
    use hotshot_query_service_types::availability::TransactionIndex;
    use hotshot_types::{
        addr::NetAddr,
        data::ViewNumber,
        message::UpgradeLock,
        signature_key::{BLSPubKey, SchnorrPubKey},
        simple_certificate::QuorumCertificate2,
        simple_vote::{QuorumData2, VersionedVoteData},
        stake_table::supermajority_threshold,
        traits::signature_key::{SchemeId, SignatureKey, StateSignatureKey},
        utils::epoch_from_block_number,
        vote::Certificate as _,
        x25519,
    };
    use itertools::izip;
    use pretty_assertions::assert_eq;
    use versions::{
        CANONICAL_STAKE_TABLE_ORDER_VERSION, DRB_AND_HEADER_UPGRADE_VERSION, EPOCH_VERSION,
        NEW_PROTOCOL_VERSION, SLH_DSA_VERSION, Upgrade,
    };

    use super::*;
    use crate::{
        client::FallbackClient,
        storage::{LightClientSqliteOptions, SqlStorage},
        testing::{
            AlwaysTrueQuorum, TestClient, leaf_chain, random_validator, register_validator_events,
        },
    };

    #[tokio::test]
    #[test_log::test]
    async fn test_block_height() {
        let client = TestClient::default();
        let db = SqlStorage::default().await.unwrap();

        let (lc, metrics) = metered(db.clone(), &client, client.genesis().await);
        let gauge = metrics.get_gauge("follower_block_height").unwrap();

        // Test empty block height.
        assert_eq!(lc.block_height().await.unwrap(), 0);
        assert_eq!(gauge.get(), 0);

        // Local block height greater than server.
        let leaf = leaf_chain(1..2, DRB_AND_HEADER_UPGRADE_VERSION)
            .await
            .remove(0);
        db.insert_leaf(leaf).await.unwrap();
        assert_eq!(lc.block_height().await.unwrap(), 2);
        assert_eq!(gauge.get(), 2);

        // Server block height greater than local.
        client.leaf(2).await;
        assert_eq!(lc.block_height().await.unwrap(), 3);
        assert_eq!(gauge.get(), 3);
        // In the process of verifying the block height, we should have fetched and stored the
        // latest leaf.
        assert_eq!(db.block_height().await.unwrap(), 3);

        // Server lies about the block height.
        client.mock_block_height(10).await;
        client.forget_leaf(9).await;
        assert_eq!(lc.block_height().await.unwrap(), 3);
        assert_eq!(gauge.get(), 3);
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_leaf_twice() {
        let client = TestClient::default();
        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            client.genesis().await,
        );

        // Fetch the leaf for the first time. We will need to get it from the server.
        let leaf = client.remember_leaf(1).await;
        assert_eq!(lc.fetch_leaf(LeafId::Number(1)).await.unwrap(), leaf);

        // Fetching the leaf again hits the cache.
        client.forget_leaf(1).await;
        assert_eq!(lc.fetch_leaf(LeafId::Number(1)).await.unwrap(), leaf);
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_genesis_leaf_and_header() {
        let client = TestClient::default();
        let leaf = client.leaf(0).await;

        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            client.genesis().await,
        );
        assert_eq!(lc.fetch_leaf(LeafId::Number(0)).await.unwrap(), leaf);

        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            client.genesis().await,
        );
        assert_eq!(
            lc.fetch_header(BlockId::Number(0)).await.unwrap(),
            *leaf.header()
        );

        // Proofs are relative to a trusted leaf, right above genesis or further away.
        for trusted in [1, 10] {
            let lc = LightClient::from_genesis(
                SqlStorage::default().await.unwrap(),
                client.clone(),
                client.genesis().await,
            );
            lc.fetch_leaf(LeafId::Number(trusted)).await.unwrap();
            assert_eq!(lc.fetch_leaf(LeafId::Number(0)).await.unwrap(), leaf);
        }
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_leaf_upper_bound() {
        let client = TestClient::default();

        let db = SqlStorage::default().await.unwrap();
        db.insert_leaf(client.leaf(2).await).await.unwrap();

        let lc = LightClient::from_genesis(db, client.clone(), client.genesis().await);
        assert_eq!(
            lc.fetch_leaf(LeafId::Number(1)).await.unwrap(),
            client.leaf(1).await,
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_leaf_distant_upper_bound() {
        let client = TestClient::default();
        client.reject_distant_finalized_hints(16).await;

        // No header commits to these leaves, so a trusted leaf far above the requested one must not
        // be sent as the finalized hint.
        let distant = MAX_FINALIZED_HINT_DISTANCE as usize + 3;
        let lc = trusting(&client, distant).await;
        assert_eq!(
            lc.fetch_leaf(LeafId::Number(1)).await.unwrap(),
            client.leaf(1).await,
        );

        // The trusted leaf still decides about the header.
        client.fail_header_proofs().await;
        let err = lc.fetch_leaf(LeafId::Number(2)).await.unwrap_err();
        assert!(format!("{err:#}").contains("no merklized state"), "{err:#}");
    }

    /// From 0.8 on, every leaf below a trusted leaf is proven by hashes, at any distance.
    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_leaf_under_distant_trusted_leaf() {
        // A single epoch, because the test validators have no keys for a later one at 0.8.
        let client = TestClient::with_epoch_height(1000);
        client.set_upgrade(1, SLH_DSA_VERSION).await;
        let distant = MAX_FINALIZED_HINT_DISTANCE as usize + 10;
        client.leaf(distant).await;
        for height in 0..distant {
            client.forget_cert2(height).await;
        }

        for height in [0, 1, 2, distant - 2, distant - 1] {
            let leaf = client.leaf(height).await;
            for id in [LeafId::Number(height), LeafId::Hash(leaf.hash())] {
                let lc = trusting(&client, distant).await;
                assert_eq!(lc.fetch_leaf(id).await.unwrap(), leaf, "{id}");
            }
        }
    }

    /// Valid signatures do not replace a proof relative to the trusted leaf.
    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_leaf_below_trusted_leaf_rejects_signature_proof() {
        let client = TestClient::default();
        client.set_upgrade(1, SLH_DSA_VERSION).await;
        client.leaf(5).await;
        client.ignore_finalized_hints().await;

        for height in [1, 3, 4] {
            let hash = client.leaf(height).await.hash();
            for id in [LeafId::Number(height), LeafId::Hash(hash)] {
                let lc = trusting(&client, 5).await;
                let err = lc.fetch_leaf(id).await.unwrap_err();
                assert!(
                    format!("{err:#}").contains("server returned a signature proof"),
                    "{id}: {err:#}"
                );
            }
        }

        // The same proofs are good enough where there is no trusted leaf to compare with.
        let lc = trusting(&client, 1).await;
        let leaf = client.leaf(3).await;
        let id = LeafId::Hash(leaf.hash());
        assert_eq!(lc.fetch_leaf(id).await.unwrap(), leaf);
    }

    /// Around the upgrade, the header after a leaf decides which proof the leaf needs.
    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_leaf_around_upgrade() {
        let client = TestClient::default();
        client.set_upgrade(4, SLH_DSA_VERSION).await;
        client.leaf(6).await;

        for height in 1..6 {
            let lc = trusting(&client, 6).await;
            let leaf = lc.fetch_leaf(LeafId::Number(height)).await.unwrap();
            assert_eq!(leaf, client.leaf(height).await);
        }

        client.ignore_finalized_hints().await;
        for height in 1..6 {
            let lc = trusting(&client, 6).await;
            let leaf = lc.fetch_leaf(LeafId::Number(height)).await;
            // The header at height 4 is the first that commits to its parent.
            if height < 3 {
                assert_eq!(leaf.unwrap(), client.leaf(height).await);
            } else {
                leaf.unwrap_err();
            }
        }
    }

    /// The parent hash in a trusted leaf from before 0.8 may itself rest on signatures, so a leaf
    /// connected to it needs a header proof all the same.
    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_leaf_next_to_older_trusted_leaf_needs_header_proof() {
        let client = TestClient::default();
        for height in [3, 2] {
            let lc = trusting(&client, 4).await;
            let leaf = lc.fetch_leaf(LeafId::Number(height)).await.unwrap();
            assert_eq!(leaf, client.leaf(height).await);
        }

        client.fail_header_proofs().await;
        for height in [3, 2] {
            let lc = trusting(&client, 4).await;
            let err = lc.fetch_leaf(LeafId::Number(height)).await.unwrap_err();
            assert!(format!("{err:#}").contains("no merklized state"), "{err:#}");
        }
    }

    /// No signature makes up for a header that is not on the chain of the trusted leaf.
    #[tokio::test]
    #[test_log::test]
    async fn test_verify_leaf_proof_rejects_forked_header() {
        let client = TestClient::default();
        let trusted = client.leaf(4).await;
        let lc = trusting(&client, 4).await;
        let quorum = |_| AlwaysTrueQuorum::new(100);

        let mut forked = LeafProof::default();
        for leaf in leaf_chain(1..=3, DRB_AND_HEADER_UPGRADE_VERSION).await {
            forked.push(leaf);
        }
        lc.verify_leaf_proof(&forked, None, quorum).await.unwrap();
        let err = lc
            .verify_leaf_proof(&forked, Some(trusted.leaf()), quorum)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("the header under trusted leaf 4"),
            "{err:#}"
        );
    }

    /// Nor for another leaf at the height of the trusted one, which a lookup by hash can ask for.
    #[tokio::test]
    #[test_log::test]
    async fn test_verify_leaf_proof_rejects_other_leaf_at_trusted_height() {
        let client = TestClient::default();
        let trusted = client.leaf(1).await;
        let lc = trusting(&client, 1).await;
        let quorum = |_| AlwaysTrueQuorum::new(100);

        let mut forked = LeafProof::default();
        for leaf in leaf_chain(1..=3, DRB_AND_HEADER_UPGRADE_VERSION).await {
            forked.push(leaf);
        }
        lc.verify_leaf_proof(&forked, None, quorum).await.unwrap();
        let err = lc
            .verify_leaf_proof(&forked, Some(trusted.leaf()), quorum)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("where we trust leaf"), "{err:#}");
    }

    /// Fetching more old leaves than the cache holds does not make the client forget the newest leaf
    /// it trusts, and with it accept signatures for the leaves in between.
    #[tokio::test]
    #[test_log::test]
    async fn test_range_fetch_keeps_the_trusted_leaf() {
        const NUM_LEAVES: usize = 3;
        let client = TestClient::default();
        client.set_upgrade(1, SLH_DSA_VERSION).await;
        client.leaf(20).await;
        let db = LightClientSqliteOptions {
            num_leaves: NUM_LEAVES as u32,
            ..Default::default()
        }
        .connect()
        .await
        .unwrap();
        db.insert_leaf(client.leaf(20).await).await.unwrap();
        let lc = LightClient::from_genesis(db, client.clone(), client.genesis().await);

        // Backfill goes from old to new leaves, so no leaf of the range is above the next one.
        lc.fetch_leaves_in_range(1, 3 + NUM_LEAVES).await.unwrap();
        client.ignore_finalized_hints().await;
        let err = lc.fetch_leaf(LeafId::Number(10)).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("server returned a signature proof"),
            "{err:#}"
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_leaf_invalid_proof() {
        let client = TestClient::default();
        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            client.genesis().await,
        );
        client.return_invalid_proof(1).await;
        lc.fetch_leaf(LeafId::Number(1)).await.unwrap_err();
        lc.fetch_leaf(LeafId::Hash(client.leaf(1).await.hash()))
            .await
            .unwrap_err();
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_leaf_wrong_leaf() {
        let client = TestClient::default();
        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            client.genesis().await,
        );
        client.return_wrong_leaf(1, 2).await;
        lc.fetch_leaf(LeafId::Number(1)).await.unwrap_err();
        lc.fetch_leaf(LeafId::Hash(client.leaf(1).await.hash()))
            .await
            .unwrap_err();
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_header_twice() {
        let client = TestClient::default();
        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            client.genesis().await,
        );

        // Fetch the header for the first time. We will need to get it from the server.
        let leaf = client.remember_leaf(1).await;
        assert_eq!(
            lc.fetch_header(BlockId::Number(1)).await.unwrap(),
            *leaf.header()
        );

        // Fetching the header again hits the cache.
        client.forget_leaf(1).await;
        assert_eq!(
            lc.fetch_header(BlockId::Number(1)).await.unwrap(),
            *leaf.header()
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_header_upper_bound() {
        let client = TestClient::default();

        let db = SqlStorage::default().await.unwrap();
        db.insert_leaf(client.leaf(2).await).await.unwrap();

        let lc = LightClient::from_genesis(db, client.clone(), client.genesis().await);
        assert_eq!(
            lc.fetch_header(BlockId::Number(1)).await.unwrap(),
            *client.leaf(1).await.header(),
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_header_falls_back_to_leaf_chain_when_header_proof_fails() {
        let client = TestClient::default();
        client.set_upgrade(1, SLH_DSA_VERSION).await;
        client.leaf(5).await;
        client.fail_header_proofs().await;

        for height in 1..5 {
            // The chain ends at the trusted leaf, so it needs no certificate.
            client.forget_cert2(height).await;
            let lc = trusting(&client, 5).await;
            assert_eq!(
                lc.fetch_header(BlockId::Number(height)).await.unwrap(),
                *client.leaf(height).await.header(),
            );
        }
    }

    /// A server cannot make the client rely on signatures by refusing to prove a header.
    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_header_does_not_fall_back_to_signatures() {
        for version in [
            DRB_AND_HEADER_UPGRADE_VERSION,
            NEW_PROTOCOL_VERSION,
            SLH_DSA_VERSION,
        ] {
            let client = TestClient::default();
            client.set_upgrade(1, version).await;
            client.leaf(5).await;
            client.fail_header_proofs().await;
            client.ignore_finalized_hints().await;

            for height in 0..5 {
                let hash = client.leaf(height).await.block_hash();
                for id in [BlockId::Number(height), BlockId::Hash(hash)] {
                    let lc = trusting(&client, 5).await;
                    let err = lc.fetch_header(id).await.unwrap_err();
                    assert!(
                        format!("{err:#}").contains("header proof also failed"),
                        "{version} {id}: {err:#}"
                    );
                }
            }
        }
    }

    /// A trusted leaf is no obstacle to looking up a header above it by hash.
    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_header_by_hash_above_trusted_leaf() {
        for version in [DRB_AND_HEADER_UPGRADE_VERSION, SLH_DSA_VERSION] {
            let client = TestClient::default();
            client.set_upgrade(1, version).await;
            let lc = trusting(&client, 2).await;
            let leaf = client.leaf(4).await;
            assert_eq!(
                lc.fetch_header(BlockId::Hash(leaf.block_hash()))
                    .await
                    .unwrap(),
                *leaf.header(),
            );
        }
    }

    /// Fetching a cert2 that claims an epoch other than its height's fails, even though that
    /// epoch's quorum validly signed it.
    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_certificate2_wrong_epoch_rejected() {
        let client = TestClient::with_epoch_height(10);
        client.register_network_info().await;
        client.set_upgrade(1, NEW_PROTOCOL_VERSION).await;
        client.serve_cert2s().await;
        let genesis = client.genesis().await;
        let epoch = genesis.first_epoch_with_dynamic_stake_table + 1;
        let height = root_block_in_epoch(*epoch, 10);
        let (lc, metrics) = metered(SqlStorage::default().await.unwrap(), &client, genesis);

        assert!(lc.fetch_certificate2(height).await.unwrap().is_some());
        // Honest cert2s on both sides of an epoch boundary still verify.
        let last = *epoch * 10;
        assert_eq!(epoch_from_block_number(last, 10), *epoch);
        assert_eq!(epoch_from_block_number(last + 1, 10), *epoch + 1);
        assert!(lc.fetch_certificate2(last).await.unwrap().is_some());
        assert!(lc.fetch_certificate2(last + 1).await.unwrap().is_some());

        client
            .sign_cert2_with_epoch(height as usize, epoch - 1)
            .await;
        let err = lc.fetch_certificate2(height).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("does not match the epoch"),
            "{err:#}"
        );
        assert_eq!(
            metrics.get_counter("verification_failures").unwrap().get(),
            1
        );
    }

    /// Fetching a cert2 for a block before `NEW_PROTOCOL_VERSION` fails, even though the quorum
    /// of the block's epoch validly signed it.
    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_certificate2_before_new_protocol_rejected() {
        let client = TestClient::with_epoch_height(10);
        client.register_network_info().await;
        let genesis = client.genesis().await;
        let epoch = genesis.first_epoch_with_dynamic_stake_table + 1;
        let height = root_block_in_epoch(*epoch, 10);
        client.set_upgrade(height + 50, NEW_PROTOCOL_VERSION).await;
        client.serve_cert2s().await;
        client.sign_cert2_for_leaf(height as usize).await;
        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            genesis,
        );

        let err = lc.fetch_certificate2(height).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("before the new protocol"),
            "{err:#}"
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_header_reports_header_proof_error_when_fallback_fails() {
        let client = TestClient::default();

        let db = SqlStorage::default().await.unwrap();
        db.insert_leaf(client.leaf(2).await).await.unwrap();
        client.fail_header_proofs().await;
        client.forget_leaf(1).await;

        let lc = LightClient::from_genesis(db, client.clone(), client.genesis().await);
        let err = lc.fetch_header(BlockId::Number(1)).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("header proof also failed: no merklized state at root 2"),
            "{err:#}"
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_header_invalid_proof() {
        let client = TestClient::default();
        let db = SqlStorage::default().await.unwrap();

        // Start with an upper bound, so that `fetch_header` goes through the `client.header_proof`
        // path.
        db.insert_leaf(client.leaf(2).await).await.unwrap();

        let lc = LightClient::from_genesis(db, client.clone(), client.genesis().await);
        client.return_invalid_proof(1).await;

        let err = lc.fetch_header(BlockId::Number(1)).await.unwrap_err();
        assert!(err.to_string().contains("invalid header proof"), "{err:#}");
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_header_wrong_header() {
        let client = TestClient::default();
        let db = SqlStorage::default().await.unwrap();

        // Start with an upper bound, so that `fetch_header` goes through the `client.header_proof`
        // path.
        db.insert_leaf(client.leaf(2).await).await.unwrap();

        let lc = LightClient::from_genesis(db, client.clone(), client.genesis().await);
        client.return_wrong_leaf(1, 0).await;

        let err = lc.fetch_header(BlockId::Number(1)).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("server returned a valid header proof for the wrong header"),
            "{err:#}"
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_leaves_in_range() {
        let client = TestClient::default();
        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            client.genesis().await,
        );

        // Fetch leaves in range [1,3) for the first time. We will need to get them from the server.
        let leaf1 = client.remember_leaf(1).await;
        let leaf2 = client.remember_leaf(2).await;
        client.remember_leaf(3).await;

        let leaves = lc.fetch_leaves_in_range(1, 3).await.unwrap();

        assert_eq!(leaves, vec![leaf1.clone(), leaf2.clone()]);

        // now remove from server and this time it should be able to fetch from local db
        client.forget_leaf(1).await;
        client.forget_leaf(2).await;
        let leaves = lc.fetch_leaves_in_range(1, 3).await.unwrap();
        assert_eq!(leaves, vec![leaf1, leaf2]);
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_leaves_in_range_uncached() {
        let client = TestClient::default();
        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            client.genesis().await,
        );
        let leaf1 = client.remember_leaf(1).await;
        let leaf2 = client.remember_leaf(2).await;
        let leaf3 = client.remember_leaf(3).await;

        let leaves = lc.fetch_leaves_in_range_uncached(1, 4).await.unwrap();
        assert_eq!(leaves, vec![leaf1, leaf2, leaf3.clone()]);

        // Only the proven last leaf is cached; the ones chained to it are not.
        assert_eq!(lc.db.get_leaves_in_range(1, 4).await.unwrap(), vec![leaf3]);
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_headers_in_range() {
        let client = TestClient::default();
        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            client.genesis().await,
        );

        // Fetch headers in range [1,3) for the first time. We will need to get them from the server.
        let leaf1 = client.remember_leaf(1).await;
        let leaf2 = client.remember_leaf(2).await;
        client.remember_leaf(3).await;

        let headers = lc.fetch_headers_in_range(1, 3).await.unwrap();

        assert_eq!(
            headers,
            vec![leaf1.header().clone(), leaf2.header().clone()]
        );

        // now remove from server and this time it should be able to fetch from local db
        client.forget_leaf(1).await;
        client.forget_leaf(2).await;
        let headers = lc.fetch_headers_in_range(1, 3).await.unwrap();
        assert_eq!(
            headers,
            vec![leaf1.header().clone(), leaf2.header().clone()]
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_leaves_in_range_invalid_proof() {
        let client = TestClient::default();
        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            client.genesis().await,
        );
        client.return_invalid_proof(2).await;
        let err = lc.fetch_leaves_in_range(1, 3).await.unwrap_err();
        assert!(err.to_string().contains("empty leaf chain"), "{err:#}");
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_headers_in_range_invalid_proof() {
        let client = TestClient::default();
        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            client.genesis().await,
        );
        client.return_invalid_proof(2).await;
        let err = lc.fetch_headers_in_range(1, 3).await.unwrap_err();
        assert!(err.to_string().contains("empty leaf chain"), "{err:#}");
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_leaves_in_range_wrong_leaf() {
        let client = TestClient::default();
        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            client.genesis().await,
        );
        client.return_wrong_leaf(1, 2).await;
        let err = lc.fetch_leaves_in_range(1, 4).await.unwrap_err();
        assert!(err.to_string().contains("leaf hash mismatch"), "{err:#}");
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_leaves_for_ranges() {
        let client = TestClient::default();
        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            client.genesis().await,
        );

        let mut expected = vec![];
        for height in [1usize, 2, 5, 6, 7] {
            expected.push(client.leaf(height).await);
        }
        let fetched = lc.fetch_leaves_for_ranges(&[1..3, 5..8]).await.unwrap();
        assert_eq!(fetched, expected);
    }

    // Pins the coalescing cap written out in fetch_leaves_for_ranges to the default it copies.
    #[test]
    fn coalescing_cap_matches_query_service_default() {
        assert_eq!(
            hotshot_query_service::availability::Options::default().small_object_range_limit,
            500
        );
    }

    // Touching ranges are what the scanner sends when a run straddles a chunk boundary, so they
    // must pass; unordered or overlapping ones must not, or the positional pairing downstream
    // would silently misalign.
    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_leaves_for_ranges_ordering() {
        let client = TestClient::default();
        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            client.genesis().await,
        );

        let mut expected = vec![];
        for height in 1..5usize {
            expected.push(client.leaf(height).await);
        }
        assert_eq!(
            lc.fetch_leaves_for_ranges(&[1..3, 3..5]).await.unwrap(),
            expected
        );
        for ranges in [[5..8, 1..3], [1..4, 3..6]] {
            let err = lc.fetch_leaves_for_ranges(&ranges).await.unwrap_err();
            assert!(err.to_string().contains("ascending"), "{err:#}");
        }
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_leaves_for_ranges_wrong_leaf() {
        let client = TestClient::default();
        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            client.genesis().await,
        );

        // A substituted leaf fails the span's chain walk. The ranges request and the per-run path
        // that failure falls through to must reject it too.
        client.return_wrong_leaf(1, 2).await;
        #[allow(clippy::single_range_in_vec_init)]
        let err = lc.fetch_leaves_for_ranges(&[1..4]).await.unwrap_err();
        assert!(err.to_string().contains("leaf hash mismatch"), "{err:#}");
    }

    // Gaps too wide to coalesce into one span: the bulk of the leaves come from the ranges request
    // endpoint and each run is anchored by its own proof.
    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_leaves_for_ranges_wide_span() {
        let client = TestClient::default();
        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            client.genesis().await,
        );

        let mut expected = vec![];
        for height in [1usize, 2, 60, 61, 62] {
            expected.push(client.leaf(height).await);
        }
        let fetched = lc.fetch_leaves_for_ranges(&[1..3, 60..63]).await.unwrap();
        assert_eq!(fetched, expected);
    }

    // The gaps are too wide to coalesce, so this reaches the ranges endpoint and exercises the
    // fallback when it fails; a coalesced span never asks the ranges endpoint at all.
    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_leaves_for_ranges_without_ranges_endpoint() {
        let client = TestClient::default();
        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            client.genesis().await,
        );
        client.fail_leaf_ranges().await;

        let mut expected = vec![];
        for height in [1usize, 2, 60, 61, 62] {
            expected.push(client.leaf(height).await);
        }
        let fetched = lc.fetch_leaves_for_ranges(&[1..3, 60..63]).await.unwrap();
        assert_eq!(fetched, expected);
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_headers_in_range_wrong_leaf() {
        let client = TestClient::default();
        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            client.genesis().await,
        );
        client.return_wrong_leaf(1, 2).await;
        let err = lc.fetch_headers_in_range(1, 4).await.unwrap_err();
        assert!(err.to_string().contains("leaf hash mismatch"), "{err:#}");
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_stake_table_twice_cache() {
        let client = TestClient::default();
        let genesis = client.genesis().await;
        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            genesis.clone(),
        );

        // Fetch a dynamic stake table for the first time. We will need to get it from the server.
        let epoch = genesis.first_epoch_with_dynamic_stake_table + 5;
        let expected = client.quorum_for_epoch(epoch).await.into();
        assert_eq!(*lc.quorum_for_epoch(epoch).await.unwrap(), expected);

        // Fetching the stake table again hits the cache.
        client.forget_quorum(epoch).await;
        assert_eq!(*lc.quorum_for_epoch(epoch).await.unwrap(), expected);
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_stake_table_twice_storage() {
        let db = SqlStorage::default().await.unwrap();
        let client = TestClient::default();
        let genesis = client.genesis().await;
        let lc = LightClient::from_genesis(db.clone(), client.clone(), genesis.clone());

        // Fetch a dynamic stake table for the first time. We will need to get it from the server.
        let epoch = genesis.first_epoch_with_dynamic_stake_table + 5;
        let expected = client.quorum_for_epoch(epoch).await.into();
        assert_eq!(*lc.quorum_for_epoch(epoch).await.unwrap(), expected);

        // Even if the in-memory cache is cleared, we can still get this stake table without hitting
        // the server, but fetching from the database.
        client.forget_quorum(epoch).await;
        let lc = LightClient::from_genesis(db, client.clone(), genesis);
        assert_eq!(*lc.quorum_for_epoch(epoch).await.unwrap(), expected);
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_stake_table_catchup_from_lower_bound() {
        let db = SqlStorage::default().await.unwrap();
        let client = TestClient::default();
        let genesis = client.genesis().await;
        let lc = LightClient::from_genesis(db.clone(), client.clone(), genesis.clone());

        // Fetch a stake table, causing it to be stored in the stake table, making it usable as a
        // lower bound for later catchup.
        let epoch = genesis.first_epoch_with_dynamic_stake_table + 5;
        lc.quorum_for_epoch(epoch).await.unwrap();

        // Cause the server to forget older epochs' stake table events, so that we can only catch up
        // successfully if we start from the saved lower bound.
        for epoch in 0..*epoch - 1 {
            client.forget_quorum(EpochNumber::new(epoch)).await;
        }

        // Fetch a future stake table, catching up from the saved lower bound.
        let expected = client.quorum_for_epoch(epoch + 5).await.into();
        assert_eq!(*lc.quorum_for_epoch(epoch + 5).await.unwrap(), expected);
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_stake_table_catchup_without_header_proofs() {
        let client = TestClient::with_epoch_height(10);
        let genesis = client.genesis().await;
        let epoch = genesis.first_epoch_with_dynamic_stake_table + 5;
        let above_every_root = root_block_in_epoch(*epoch + 1, 10) as usize;
        client.leaf(above_every_root).await;
        client.fail_header_proofs().await;

        // With a trusted leaf above the epoch roots, their headers must be proven under it.
        let lc = trusting(&client, above_every_root).await;
        let err = lc.quorum_for_epoch(epoch).await.unwrap_err();
        assert!(format!("{err:#}").contains("no merklized state"), "{err:#}");

        // Without one, the stake table of each epoch proves the next root.
        let db = SqlStorage::default().await.unwrap();
        let lc = LightClient::from_genesis(db, client.clone(), genesis);
        let expected = client.quorum_for_epoch(epoch).await.into();
        assert_eq!(*lc.quorum_for_epoch(epoch).await.unwrap(), expected);
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_stake_table_cache_removal() {
        let db = SqlStorage::default().await.unwrap();
        let client = TestClient::default();
        let genesis = client.genesis().await;
        let lc = LightClient::from_genesis_with_options(
            db.clone(),
            client.clone(),
            genesis.clone(),
            LightClientOptions {
                num_stake_tables_in_memory: 2,
            },
        );

        // Fetch two stake tables, causing the cache to be filled up.
        for i in 0..2 {
            let epoch = genesis.first_epoch_with_dynamic_stake_table + 5 + i;
            assert_eq!(
                *lc.quorum_for_epoch(epoch).await.unwrap(),
                client.quorum_for_epoch(epoch).await.into(),
            );
        }
        assert_eq!(lc.stake_tables.read().await.len(), 2);

        // Fetch a third stake table, causing the second-oldest stake table to be deleted.
        assert_eq!(
            *lc.quorum_for_epoch(genesis.first_epoch_with_dynamic_stake_table + 10)
                .await
                .unwrap(),
            client
                .quorum_for_epoch(genesis.first_epoch_with_dynamic_stake_table + 10)
                .await
                .into(),
        );
        assert_eq!(lc.stake_tables.read().await.len(), 2);

        // Even if the server forgets all earlier stake tables, we can still catch up because we
        // didn't remove the lower bound stake table.
        let epoch = genesis.first_epoch_with_dynamic_stake_table + 6;
        for i in 0..*epoch {
            client.forget_quorum(EpochNumber::new(i)).await;
        }
        assert_eq!(
            *lc.quorum_for_epoch(epoch).await.unwrap(),
            client.quorum_for_epoch(epoch).await.into(),
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_stake_table_invalid() {
        let db = SqlStorage::default().await.unwrap();
        let client = TestClient::default();
        let genesis = client.genesis().await;
        let lc = LightClient::from_genesis(db.clone(), client.clone(), genesis.clone());

        let epoch = genesis.first_epoch_with_dynamic_stake_table + 5;
        client.return_invalid_quorum(epoch).await;
        let err = lc.quorum_for_epoch(epoch).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("does not match reconstructed hash"),
            "{err:#}"
        );
    }

    /// A peer that answers with a bad proof is passed over for the next one.
    #[tokio::test]
    #[test_log::test]
    async fn test_bad_proof_moves_to_next_peer() {
        let good = TestClient::default();
        good.set_upgrade(1, SLH_DSA_VERSION).await;
        good.leaf(6).await;
        let leaf = good.leaf(3).await;

        let invalid = good.fork().await;
        invalid.return_invalid_proof(3).await;
        let wrong = good.fork().await;
        wrong.return_wrong_leaf(3, 4).await;
        let signatures = good.fork().await;
        signatures.ignore_finalized_hints().await;
        signatures.fail_header_proofs().await;

        for bad in [invalid, wrong, signatures] {
            let (lc, _) = trusting_peers(&[&bad, &good], 6).await;
            assert_eq!(lc.fetch_leaf(LeafId::Number(3)).await.unwrap(), leaf);

            let (lc, _) = trusting_peers(&[&bad, &good], 6).await;
            let header = lc.fetch_header(BlockId::Number(3)).await.unwrap();
            assert_eq!(header, *leaf.header());

            let (lc, metrics) = trusting_peers(&[&bad, &bad], 6).await;
            lc.fetch_leaf(LeafId::Number(3)).await.unwrap_err();
            // Both peers were asked, and both answers rejected.
            let failures = metrics.get_counter("verification_failures").unwrap();
            assert_eq!(failures.get(), 2);
        }
    }

    /// The headers of leaves from before 0.8 are checked with one request, however many there are.
    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_leaves_in_range_checks_unbound_headers() {
        for (upgrade, range, requests) in [
            // No leaf is from 0.8.
            (None, 1..6, 1),
            (None, 3..6, 1),
            // The empty tree below genesis is known.
            (None, 0..6, 0),
            // Every leaf has a child from 0.8, the last one before the upgrade included.
            (Some(1), 1..6, 0),
            (Some(1), 0..6, 0),
            (Some(3), 2..6, 0),
            // The lowest leaf does not.
            (Some(3), 1..6, 1),
            (Some(5), 1..6, 1),
        ] {
            let client = TestClient::default();
            if let Some(height) = upgrade {
                client.set_upgrade(height, SLH_DSA_VERSION).await;
            }
            let mut expected = vec![];
            for height in range.clone() {
                expected.push(client.leaf(height).await);
            }

            let lc = trusting(&client, range.end - 1).await;
            let leaves = lc.fetch_leaves_in_range(range.start, range.end).await;
            assert_eq!(leaves.unwrap(), expected);
            assert_eq!(
                client.header_proof_requests().await,
                requests,
                "{range:?}, upgrade at {upgrade:?}"
            );
        }
    }

    /// With the keys from before 0.8, an attacker can sign another chain of leaves up to a header
    /// that is under the trusted leaf. That header still gives the others away.
    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_leaves_in_range_rejects_forged_header() {
        let client = TestClient::default();
        client.leaf(10).await;

        for forged_height in [1, 2, 3] {
            let forged = client.fork().await;
            forged.forge_header(forged_height, 6).await;

            for start in [0, 1] {
                let (lc, metrics) = trusting_peers(&[&forged], 10).await;
                // The last leaf of the range has the right header, and valid signatures.
                let end = lc.fetch_leaf(LeafId::Number(4)).await.unwrap();
                assert_ne!(end, client.leaf(4).await);
                assert_eq!(end.header(), client.leaf(4).await.header());
                assert_eq!(end.leaf().parent_commitment(), forged.leaf(3).await.hash());

                let err = lc.fetch_leaves_in_range(start, 5).await.unwrap_err();
                assert!(format!("{err:#}").contains("block Merkle root"), "{err:#}");
                assert!(lc.db.get_leaves_in_range(0, 4).await.unwrap().is_empty());
                let failures = metrics.get_counter("verification_failures").unwrap();
                assert_eq!(failures.get(), 1);
            }
        }
    }

    /// A header that commits to its parent leaf does not vouch for any other leaf.
    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_leaves_in_range_rejects_leaf_its_child_header_contradicts() {
        let client = TestClient::default();
        client.set_upgrade(1, SLH_DSA_VERSION).await;
        client.leaf(6).await;
        let forged_header = client.fork().await;
        forged_header.forge_header(2, 4).await;
        // Here every header is right.
        let forged_leaf = client.fork().await;
        forged_leaf.forge_leaf(2, 4).await;
        assert_eq!(
            forged_leaf.leaf(2).await.header(),
            client.leaf(2).await.header()
        );
        assert_ne!(forged_leaf.leaf(2).await, client.leaf(2).await);

        for forged in [forged_leaf, forged_header] {
            let lc = trusting(&forged, 4).await;
            let err = lc.fetch_leaves_in_range(1, 5).await.unwrap_err();
            assert!(
                err.to_string().contains("commits to parent leaf"),
                "{err:#}"
            );

            // Such a leaf does not get to be the end of a range either, whoever signed it.
            forged.sign_cert2_for_leaf(4).await;
            let genesis = forged.genesis().await;
            let db = SqlStorage::default().await.unwrap();
            let lc = LightClient::from_genesis(db, forged, genesis);
            let err = lc.fetch_leaf(LeafId::Number(4)).await.unwrap_err();
            assert!(
                err.to_string().contains("commits to parent leaf"),
                "{err:#}"
            );
        }
    }

    /// A header from 0.8 commits to its parent leaf, so there is no other chain below it.
    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_leaves_in_range_rejects_forged_header_below_upgrade() {
        let client = TestClient::default();
        client.set_upgrade(4, SLH_DSA_VERSION).await;
        client.leaf(6).await;
        client.forge_header(2, 3).await;

        let lc = trusting(&client, 6).await;
        let err = lc.fetch_leaves_in_range(1, 7).await.unwrap_err();
        assert!(err.to_string().contains("leaf hash mismatch"), "{err:#}");
        assert!(lc.db.get_leaves_in_range(0, 6).await.unwrap().is_empty());
    }

    /// Data that is verified against a header or a chain of leaves is retried like a proof.
    #[tokio::test]
    #[test_log::test]
    async fn test_bad_data_moves_to_next_peer() {
        let good = TestClient::default();
        let namespace = NamespaceId::from(1u32);
        let tx = Transaction::new(namespace, vec![1, 2, 3]);
        good.add_block(3, vec![tx.clone()]).await;
        good.leaf(62).await;

        let bad = good.fork().await;
        bad.return_wrong_leaf(2, 4).await;
        bad.return_invalid_payload(3).await;
        let (lc, _) = trusting_peers(&[&bad, &good], 6).await;
        let leaves = lc.fetch_leaves_in_range(1, 5).await.unwrap();
        assert_eq!(leaves[1], good.leaf(2).await);

        // These are too far apart to be fetched as one range.
        let forged = good.fork().await;
        forged.forge_header(2, 2).await;
        let (lc, metrics) = trusting_peers(&[&forged, &good], 62).await;
        let leaves = lc.fetch_leaves_for_ranges(&[1..4, 60..63]).await.unwrap();
        assert_eq!(leaves[1], good.leaf(2).await);
        // The next peer was asked for all ranges, before asking the first one for each range.
        let failures = metrics.get_counter("verification_failures").unwrap();
        assert_eq!(failures.get(), 1);

        // The proof that the headers of a range are checked with.
        let invalid = good.fork().await;
        invalid.return_invalid_proof(1).await;
        let unavailable = good.fork().await;
        unavailable.fail_header_proofs().await;
        for bad in [invalid, unavailable] {
            let (lc, _) = trusting_peers(&[&bad, &good], 4).await;
            lc.fetch_leaves_in_range(2, 5).await.unwrap();
            let (lc, _) = trusting_peers(&[&bad], 4).await;
            lc.fetch_leaves_in_range(2, 5).await.unwrap_err();
        }

        let payload = lc.fetch_payload(BlockId::Number(3)).await.unwrap();
        assert_eq!(*payload.data(), good.payload(3).await);

        let bad = good.fork().await;
        bad.return_invalid_proof(3).await;
        let (lc, _) = trusting_peers(&[&bad, &good], 6).await;
        let txs = lc.fetch_namespace(BlockId::Number(3), namespace).await;
        assert_eq!(txs.unwrap(), [tx]);
    }

    /// So is a range of data, where one bad item makes the answer useless.
    #[tokio::test]
    #[test_log::test]
    async fn test_bad_range_data_moves_to_next_peer() {
        let good = TestClient::default();
        let namespace = NamespaceId::from(1u32);
        let tx = Transaction::new(namespace, vec![1, 2, 3]);
        good.add_block(3, vec![tx.clone()]).await;
        good.leaf(62).await;
        let bad = good.fork().await;
        bad.return_invalid_payload(3).await;

        for heights in [vec![2, 3, 4], vec![2, 3, 4, 60, 61, 62]] {
            let (lc, metrics) = trusting_peers(&[&bad, &good], 62).await;
            let fetched = if heights.len() == 3 {
                lc.fetch_blocks_and_vid_common_in_range(2, 5).await
            } else {
                lc.fetch_blocks_and_vid_common_for_ranges(&[2..5, 60..63])
                    .await
            }
            .unwrap();
            assert_eq!(fetched.len(), heights.len());
            for ((block, _), height) in fetched.iter().zip(heights) {
                assert_eq!(block.height(), height);
                assert_eq!(*block.payload(), good.payload(height as usize).await);
            }
            let failures = metrics.get_counter("verification_failures").unwrap();
            assert_eq!(failures.get(), 1);
        }

        let (lc, _) = trusting_peers(&[&bad, &good], 62).await;
        let txs = lc.fetch_namespaces_in_range(3, 4, namespace).await;
        assert_eq!(txs.unwrap(), [vec![tx.clone()]]);
        let txs = lc.fetch_all_namespaces_in_range(3, 4, &[namespace]).await;
        assert_eq!(txs.unwrap(), [HashMap::from([(namespace, vec![tx])])]);
    }

    /// Stake tables decide which signatures count, so events from one peer must not spoil the proofs
    /// of the others.
    #[tokio::test]
    #[test_log::test]
    async fn test_bad_stake_table_events_move_to_next_peer() {
        let good = TestClient::with_epoch_height(10);
        let leaf = good.leaf(65).await;
        let epoch = good.genesis().await.first_epoch_with_dynamic_stake_table + 2;
        assert!(epoch_from_block_number(leaf.height(), 10) > *epoch);

        let invalid = good.fork().await;
        invalid.return_invalid_quorum(epoch).await;
        let missing = good.fork().await;
        missing.forget_quorum(epoch).await;
        for bad in [invalid, missing] {
            let lc = untrusting_peers(&[&bad, &good]).await;
            assert_eq!(lc.fetch_leaf(LeafId::Number(65)).await.unwrap(), leaf);
            assert_eq!(
                *lc.quorum_for_epoch(epoch).await.unwrap(),
                good.quorum_for_epoch(epoch).await.into()
            );

            let lc = untrusting_peers(&[&bad, &bad]).await;
            lc.fetch_leaf(LeafId::Number(65)).await.unwrap_err();
        }
    }

    /// A light client of `peers`, tried in order, that knows only the genesis.
    async fn untrusting_peers(
        peers: &[&TestClient],
    ) -> LightClient<SqlStorage, FallbackClient<TestClient>> {
        let genesis = peers[0].genesis().await;
        let client = FallbackClient::new(peers.iter().copied().cloned().collect()).unwrap();
        LightClient::from_genesis(SqlStorage::default().await.unwrap(), client, genesis)
    }

    /// A light client of `peers`, tried in order, that trusts the leaf at `height`.
    async fn trusting_peers(
        peers: &[&TestClient],
        height: usize,
    ) -> (
        LightClient<SqlStorage, FallbackClient<TestClient>>,
        PrometheusMetrics,
    ) {
        let db = SqlStorage::default().await.unwrap();
        db.insert_leaf(peers[0].leaf(height).await).await.unwrap();
        let genesis = peers[0].genesis().await;
        let client = FallbackClient::new(peers.iter().copied().cloned().collect()).unwrap();
        let metrics = PrometheusMetrics::default();
        let lc = LightClient::from_genesis(db, client, genesis)
            .with_metrics(LightClientMetrics::new(&metrics));
        (lc, metrics.get_subgroup(["light_client"]).unwrap())
    }

    /// A light client that trusts the leaf at `height`, and has no other.
    async fn trusting(client: &TestClient, height: usize) -> LightClient<SqlStorage, TestClient> {
        let db = SqlStorage::default().await.unwrap();
        db.insert_leaf(client.leaf(height).await).await.unwrap();
        LightClient::from_genesis(db, client.clone(), client.genesis().await)
    }

    /// A light client reporting to a fresh registry, with that registry's `light_client` group.
    fn metered(
        db: SqlStorage,
        client: &TestClient,
        genesis: Genesis,
    ) -> (LightClient<SqlStorage, TestClient>, PrometheusMetrics) {
        let metrics = PrometheusMetrics::default();
        let lc = LightClient::from_genesis(db, client.clone(), genesis)
            .with_metrics(LightClientMetrics::new(&metrics));
        (lc, metrics.get_subgroup(["light_client"]).unwrap())
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_stake_table_catchup_metrics() {
        let client = TestClient::default();
        let genesis = client.genesis().await;
        let (lc, metrics) = metered(
            SqlStorage::default().await.unwrap(),
            &client,
            genesis.clone(),
        );

        let first = genesis.first_epoch_with_dynamic_stake_table;
        let target = first + 5;
        lc.quorum_for_epoch(target).await.unwrap();

        assert_eq!(
            metrics.get_gauge("latest_stake_table_epoch").unwrap().get(),
            *target as usize
        );
        assert_eq!(metrics.get_gauge("stake_table_backlog").unwrap().get(), 0);
        // The walk starts just below the first dynamic epoch, so it replays `first..=target`.
        assert_eq!(
            metrics
                .get_histogram("stake_table_catchup_duration")
                .unwrap()
                .sample_count(),
            6
        );
        assert!(
            metrics
                .get_histogram("db_read_duration")
                .unwrap()
                .sample_count()
                > 0
        );
        assert!(
            metrics
                .get_histogram("db_write_duration")
                .unwrap()
                .sample_count()
                >= 6
        );

        lc.quorum_for_epoch(first + 1).await.unwrap();
        assert_eq!(
            metrics.get_gauge("latest_stake_table_epoch").unwrap().get(),
            *target as usize
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_latest_stake_table_epoch_metric_after_restart() {
        let db = SqlStorage::default().await.unwrap();
        let client = TestClient::default();
        let genesis = client.genesis().await;
        let target = genesis.first_epoch_with_dynamic_stake_table + 5;
        LightClient::from_genesis(db.clone(), client.clone(), genesis.clone())
            .quorum_for_epoch(target)
            .await
            .unwrap();

        let (lc, metrics) = metered(db, &client, genesis);
        lc.quorum_for_epoch(target).await.unwrap();

        assert_eq!(
            metrics.get_gauge("latest_stake_table_epoch").unwrap().get(),
            *target as usize
        );
        assert_eq!(
            metrics
                .get_histogram("stake_table_catchup_duration")
                .unwrap()
                .sample_count(),
            0
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_stake_table_catchup_metrics_on_failure() {
        let client = TestClient::default();
        let genesis = client.genesis().await;
        let (lc, metrics) = metered(
            SqlStorage::default().await.unwrap(),
            &client,
            genesis.clone(),
        );

        let first = genesis.first_epoch_with_dynamic_stake_table;
        client.return_invalid_quorum(first + 3).await;
        lc.quorum_for_epoch(first + 5).await.unwrap_err();

        assert_eq!(
            metrics.get_gauge("latest_stake_table_epoch").unwrap().get(),
            *first as usize + 2
        );
        assert_eq!(metrics.get_gauge("stake_table_backlog").unwrap().get(), 0);
        assert_eq!(
            metrics.get_counter("verification_failures").unwrap().get(),
            1
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_verification_failures_invalid_stake_table_under_leaf_proof() {
        let client = TestClient::with_epoch_height(10);
        let genesis = client.genesis().await;
        let (lc, metrics) = metered(
            SqlStorage::default().await.unwrap(),
            &client,
            genesis.clone(),
        );

        // Height 45 is in epoch 5, so verifying its leaf replays up to the invalid stake table.
        let epoch = genesis.first_epoch_with_dynamic_stake_table + 2;
        assert_eq!(epoch_from_block_number(45, 10), *epoch);
        client.leaf(45).await;
        client.return_invalid_quorum(epoch).await;
        lc.fetch_leaf(LeafId::Number(45)).await.unwrap_err();

        assert_eq!(
            metrics.get_counter("verification_failures").unwrap().get(),
            1
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_verification_failures_wrong_leaf() {
        let client = TestClient::default();
        let (lc, metrics) = metered(
            SqlStorage::default().await.unwrap(),
            &client,
            client.genesis().await,
        );

        client.return_wrong_leaf(1, 2).await;
        lc.fetch_headers_in_range(1, 4).await.unwrap_err();

        assert_eq!(
            metrics.get_counter("verification_failures").unwrap().get(),
            1
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_verification_failures_ignore_unavailable_stake_table() {
        let client = TestClient::with_epoch_height(10);
        let (lc, metrics) = metered(
            SqlStorage::default().await.unwrap(),
            &client,
            client.genesis().await,
        );

        // Verifying a leaf in a dynamic epoch needs stake tables the server no longer has.
        client.leaf(50).await;
        for epoch in 0..10 {
            client.forget_quorum(EpochNumber::new(epoch)).await;
        }
        lc.fetch_leaf(LeafId::Number(50)).await.unwrap_err();

        assert_eq!(
            metrics.get_counter("verification_failures").unwrap().get(),
            0
        );
    }

    /// Regression: epoch-root leaf proofs must locate a 2-chain when views immediately after
    /// the root are non-contiguous. Alternates failed view (gap) and ok view past the root.
    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_stake_table_catchup_with_view_gaps_after_root() {
        let client = TestClient::with_epoch_height(10);
        let genesis = client.genesis().await;
        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            genesis.clone(),
        );

        let target_epoch = genesis.first_epoch_with_dynamic_stake_table + 1;
        let root_height = root_block_in_epoch(*target_epoch - 1, 10) as usize;
        for i in [0, 2, 4] {
            client.add_view_gap_after(root_height + i).await;
        }

        let expected = client.quorum_for_epoch(target_epoch).await.into();
        assert_eq!(*lc.quorum_for_epoch(target_epoch).await.unwrap(), expected);
    }

    /// Regression: epoch-transition QC verification must actually check `next_epoch_qc`
    /// against the next epoch's quorum.
    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_stake_table_catchup_rejects_tampered_next_epoch_qc() {
        let client = TestClient::with_epoch_height(10);
        let genesis = client.genesis().await;
        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            genesis.clone(),
        );

        let target_epoch = genesis.first_epoch_with_dynamic_stake_table + 1;
        let root_height = root_block_in_epoch(*target_epoch - 1, 10) as usize;
        client.add_view_gap_after(root_height).await;
        client.corrupt_next_epoch_qc().await;

        let err = lc.quorum_for_epoch(target_epoch).await.unwrap_err();
        assert!(
            err.to_string().contains("verifying next epoch QC")
                || err
                    .chain()
                    .any(|e| e.to_string().contains("verifying next epoch QC")),
            "{err:#}"
        );
    }

    /// Regression: from-genesis catchup must seed the snapshot version by fetching the root at
    /// `first_dynamic - 2` (verified by the genesis stake table), not by reusing the version of
    /// the root in epoch `first_dynamic - 1`. Upgrades the root at `first_dynamic - 1` to
    /// CLIQUENET so it differs from the bootstrap root at `first_dynamic - 2`.
    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_stake_table_catchup_genesis_bootstrap_version() {
        let client = TestClient::with_epoch_height(10);
        let genesis = client.genesis().await;
        let db = SqlStorage::default().await.unwrap();
        let lc = LightClient::from_genesis(db.clone(), client.clone(), genesis.clone());

        let epoch = genesis.first_epoch_with_dynamic_stake_table;
        let root_height = root_block_in_epoch(*epoch - 1, 10);
        client.set_upgrade(root_height, NEW_PROTOCOL_VERSION).await;

        lc.quorum_for_epoch(epoch).await.unwrap();

        let (cached_epoch, _, cached_version, _) =
            db.stake_table_lower_bound(epoch).await.unwrap().unwrap();
        assert_eq!(cached_epoch, epoch);
        assert_eq!(cached_version, DRB_AND_HEADER_UPGRADE_VERSION);
    }

    /// Regression: iter 1 of DB-load catchup must seed from `next_stored_version`, not
    /// `stored_version`.
    ///
    /// - insert stake table for `lower_bound_epoch` with `stored_version` = V4 and
    ///   `next_stored_version` = CLIQUENET
    /// - activate the upgrade at `target_epoch_root`
    /// - request quorum for `target_epoch`
    /// - fix: seed = `next_stored_version` = CLIQUENET, filter drops all validators, errors
    /// - previous bug: seed = `stored_version` = V4, no filter, catchup wrongly succeeds
    ///
    /// Brittle: asserts that an error happens, not the filter version. Avoids x25519/p2p
    /// plumbing in the shared test client.
    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_stake_table_catchup_db_load_advances_snapshot_version() {
        use crate::client::Client;

        let client = TestClient::with_epoch_height(10);
        let genesis = client.genesis().await;
        let db = SqlStorage::default().await.unwrap();
        let lc = LightClient::from_genesis(db.clone(), client.clone(), genesis.clone());

        let lower_bound_epoch = genesis.first_epoch_with_dynamic_stake_table;
        let target_epoch = lower_bound_epoch + 1;
        let target_epoch_root = root_block_in_epoch(*target_epoch - 2, 10);

        let mut prev_state = StakeTableState::default();
        for event in client.stake_table_events(lower_bound_epoch).await.unwrap() {
            prev_state.apply_event(event).unwrap().unwrap();
        }
        db.insert_stake_table(
            lower_bound_epoch,
            &prev_state,
            DRB_AND_HEADER_UPGRADE_VERSION,
            NEW_PROTOCOL_VERSION,
        )
        .await
        .unwrap();

        client
            .set_upgrade(target_epoch_root, NEW_PROTOCOL_VERSION)
            .await;

        let err = lc.quorum_for_epoch(target_epoch).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("No validators met the minimum criteria")
                || err.chain().any(|e| e
                    .to_string()
                    .contains("No validators met the minimum criteria")),
            "{err:#}"
        );
    }

    /// Regression: catchup filtered the candidate active set at `root.version()` (root in
    /// epoch `e-1`) instead of the snapshot root's version (epoch `e-2`). When those versions
    /// differ across CLIQUENET, the LC diverges from the espresso node.
    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_stake_table_catchup_uses_snapshot_root_version() {
        use crate::client::Client;

        let client = TestClient::with_epoch_height(10);
        let genesis = client.genesis().await;
        let db = SqlStorage::default().await.unwrap();
        let lc = LightClient::from_genesis(db.clone(), client.clone(), genesis.clone());

        let prev_epoch = genesis.first_epoch_with_dynamic_stake_table;
        let target_epoch = prev_epoch + 1;
        let root_height = root_block_in_epoch(*target_epoch - 1, 10);

        let mut prev_state = StakeTableState::default();
        for event in client.stake_table_events(prev_epoch).await.unwrap() {
            prev_state.apply_event(event).unwrap().unwrap();
        }
        db.insert_stake_table(
            prev_epoch,
            &prev_state,
            DRB_AND_HEADER_UPGRADE_VERSION,
            DRB_AND_HEADER_UPGRADE_VERSION,
        )
        .await
        .unwrap();

        client.set_upgrade(root_height, NEW_PROTOCOL_VERSION).await;

        let expected = client.quorum_for_epoch(target_epoch).await.into();
        assert_eq!(*lc.quorum_for_epoch(target_epoch).await.unwrap(), expected);
    }

    /// Regression: CLIQUENET active-set filter must run on the cache-hit path using the stored
    /// version, dropping validators missing x25519/p2p.
    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_stake_table_cliquenet_filter() {
        let db = SqlStorage::default().await.unwrap();
        let client = TestClient::default();
        let genesis = client.genesis().await;
        let lc = LightClient::from_genesis(db.clone(), client.clone(), genesis.clone());

        let mut complete: RegisteredValidator<BLSPubKey> = random_validator().into();
        complete.x25519_key = Some(x25519::PublicKey::try_from([42u8; 32].as_slice()).unwrap());
        complete.p2p_addr = Some("127.0.0.1:9000".parse::<NetAddr>().unwrap());

        let incomplete: RegisteredValidator<BLSPubKey> = random_validator().into();
        assert!(incomplete.x25519_key.is_none());
        assert!(incomplete.p2p_addr.is_none());

        let mut validators = RegisteredValidatorMap::default();
        validators.insert(complete.account, complete.clone());
        validators.insert(incomplete.account, incomplete.clone());

        let complete_bls = complete.stake_table_key.expect("authenticated validator");
        let incomplete_bls = incomplete.stake_table_key.expect("authenticated validator");
        let mut used_bls = HashSet::default();
        used_bls.insert(complete_bls);
        used_bls.insert(incomplete_bls);

        let mut used_schnorr = HashSet::default();
        used_schnorr.insert(
            complete
                .state_ver_key
                .clone()
                .expect("random_validator has valid schnorr key"),
        );
        used_schnorr.insert(
            incomplete
                .state_ver_key
                .clone()
                .expect("random_validator has valid schnorr key"),
        );

        let mut used_x25519 = HashSet::default();
        used_x25519.insert(complete.x25519_key.unwrap());

        let state = StakeTableState::new(
            validators,
            Default::default(),
            used_bls,
            used_schnorr,
            used_x25519,
            Default::default(),
        );

        let epoch = genesis.first_epoch_with_dynamic_stake_table + 1;
        db.insert_stake_table(epoch, &state, NEW_PROTOCOL_VERSION, NEW_PROTOCOL_VERSION)
            .await
            .unwrap();

        let quorum = lc.quorum_for_epoch(epoch).await.unwrap();
        let expected: StakeTable = vec![StakeTableEntry {
            stake_key: complete_bls.into(),
            stake_amount: complete.stake,
        }]
        .into();
        assert_eq!(*quorum, expected);

        // Cross-check: the same state under EPOCH_VERSION (pre-cliquenet) keeps both. This
        // guards against the filter being unconditionally on.
        let pre_cliquenet = ValidatorSet::from_state(&state, EPOCH_VERSION).unwrap();
        assert_eq!(pre_cliquenet.active_validators().len(), 2);
    }

    /// Regression: catchup must thread the snapshot version end-to-end through reconstruction
    /// and cache it with each replayed epoch.
    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_stake_table_cliquenet_filter_reconstruction() {
        let db = SqlStorage::default().await.unwrap();
        let client = TestClient::default();
        let genesis = client.genesis().await;
        let lc = LightClient::from_genesis(db.clone(), client.clone(), genesis.clone());

        let epoch = genesis.first_epoch_with_dynamic_stake_table + 2;
        assert!(db.stake_table_lower_bound(epoch).await.unwrap().is_none());

        let expected = client.quorum_for_epoch(epoch).await.into();
        assert_eq!(*lc.quorum_for_epoch(epoch).await.unwrap(), expected);

        let (cached_epoch, _, cached_version, _) =
            db.stake_table_lower_bound(epoch).await.unwrap().unwrap();
        assert_eq!(cached_epoch, epoch);
        assert_eq!(cached_version, DRB_AND_HEADER_UPGRADE_VERSION);
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_payload() {
        let client = TestClient::default();
        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            client.genesis().await,
        );

        let mut hashes = vec![];
        for i in 1..10 {
            let payload = client.payload(i).await;
            let res = lc.fetch_payload(BlockId::Number(i)).await.unwrap();
            assert_eq!(res.data(), &payload);
            assert_eq!(res.height(), i as u64);
            assert_eq!(res.block_hash(), client.leaf(i).await.block_hash());
            assert_eq!(res.hash(), client.leaf(i).await.payload_hash());
            hashes.push(res.hash());
        }

        // Test ranged fetching.
        let blocks = lc.fetch_blocks_in_range(1, 10).await.unwrap();
        let vid = lc.fetch_vid_common_in_range(1, 10).await.unwrap();
        assert_eq!(blocks.len(), 9);
        assert_eq!(vid.len(), 9);
        for (i, (hash, block, vid)) in izip!(hashes, blocks, vid).enumerate() {
            assert_eq!(block.height() as usize, i + 1);
            assert_eq!(vid.height() as usize, i + 1);
            assert_eq!(block.payload_hash(), hash);
            assert_eq!(vid.payload_hash(), hash);
        }
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_payload_invalid() {
        let client = TestClient::default();
        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            client.genesis().await,
        );

        client.return_invalid_payload(1).await;
        let err = lc.fetch_payload(BlockId::Number(1)).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("commitment of payload does not match commitment in header"),
            "{err:#}"
        );
    }

    // The leaf ranges request succeeds while the payload one fails, so this exercises the payload
    // fallback on its own.
    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_blocks_for_ranges_without_ranges_endpoint() {
        let client = TestClient::default();
        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            client.genesis().await,
        );
        client.fail_payload_proof_ranges().await;
        client.payload(62).await;

        let fetched = lc
            .fetch_blocks_and_vid_common_for_ranges(&[1..3, 60..63])
            .await
            .unwrap();
        assert_eq!(
            fetched
                .iter()
                .map(|(block, _)| block.height())
                .collect::<Vec<_>>(),
            [1, 2, 60, 61, 62]
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_blocks_for_ranges_invalid_proof() {
        let client = TestClient::default();
        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            client.genesis().await,
        );
        client.payload(7).await;

        client.return_invalid_payload(6).await;
        let err = lc
            .fetch_blocks_and_vid_common_for_ranges(&[1..3, 5..8])
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("commitment of payload does not match commitment in header"),
            "{err:#}"
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_namespace() {
        let client = TestClient::default();
        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            client.genesis().await,
        );

        for i in 1..10 {
            let leaf = client.leaf(i).await;
            let payload = client.payload(i).await;

            for id in [
                BlockId::Number(i),
                BlockId::Hash(leaf.block_hash()),
                BlockId::PayloadHash(leaf.payload_hash()),
            ] {
                // Request a non-empty namespace.
                let ns_index = NsIndex::from(0);
                let tx = payload
                    .transaction(&TransactionIndex {
                        ns_index,
                        position: 0,
                    })
                    .unwrap();
                let txs = lc.fetch_namespace(id, tx.namespace()).await.unwrap();
                assert_eq!(txs, std::slice::from_ref(&tx));

                // Request an empty namespace.
                let txs = lc
                    .fetch_namespace(id, NamespaceId::from(u64::from(tx.namespace()) + 1))
                    .await
                    .unwrap();
                assert_eq!(txs, []);
            }
        }

        // Fetch by range.
        let ns = client
            .payload(1)
            .await
            .transaction(&TransactionIndex {
                ns_index: 0.into(),
                position: 0,
            })
            .unwrap()
            .namespace();
        let namespaces = lc.fetch_namespaces_in_range(1, 10, ns).await.unwrap();
        assert_eq!(namespaces.len(), 9);
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_all_namespaces_in_range() {
        let client = TestClient::default();
        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            client.genesis().await,
        );

        // Request the namespaces from the first few blocks (which may differ per block), plus one
        // that is absent everywhere.
        let mut requested = vec![];
        for height in 1..4 {
            requested.push(
                client
                    .payload(height)
                    .await
                    .transaction(&TransactionIndex {
                        ns_index: 0.into(),
                        position: 0,
                    })
                    .unwrap()
                    .namespace(),
            );
        }
        let absent =
            NamespaceId::from(requested.iter().map(|ns| u64::from(*ns)).max().unwrap() + 1);
        requested.push(absent);

        let (start, end) = (1, 10);
        let blocks = lc
            .fetch_all_namespaces_in_range(start, end, &requested)
            .await
            .unwrap();
        assert_eq!(blocks.len(), end - start);

        for (i, block) in blocks.iter().enumerate() {
            let height = i + 1;
            let header = client.leaf(height).await.header().clone();

            // The map contains exactly the requested namespaces present in this block, and the
            // absent namespace is never included.
            assert!(!block.contains_key(&absent), "block {height}");
            for &ns in &requested {
                let expected = lc
                    .fetch_namespace(BlockId::Number(height), ns)
                    .await
                    .unwrap();
                if header.ns_table().find_ns_id(&ns).is_some() {
                    assert_eq!(block.get(&ns), Some(&expected), "block {height}, ns {ns}");
                } else {
                    assert!(!block.contains_key(&ns), "block {height}, ns {ns}");
                }
            }
        }
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_all_namespaces_in_range_rejects_omitted_namespace() {
        let client = TestClient::default();
        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            client.genesis().await,
        );

        let ns = client
            .payload(1)
            .await
            .transaction(&TransactionIndex {
                ns_index: 0.into(),
                position: 0,
            })
            .unwrap()
            .namespace();
        client.omit_namespace_proofs(1).await;

        let err = lc
            .fetch_all_namespaces_in_range(1, 2, &[ns])
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("server returned no proof"),
            "{err:#}"
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_fetch_namespace_invalid() {
        let client = TestClient::default();
        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            client.genesis().await,
        );

        let payload = client.payload(1).await;
        let ns_index = NsIndex::from(0);
        let tx = payload
            .transaction(&TransactionIndex {
                ns_index,
                position: 0,
            })
            .unwrap();

        client.return_invalid_payload(1).await;
        let err = lc
            .fetch_namespace(BlockId::Number(1), tx.namespace())
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("invalid namespace proof"),
            "{err:#}"
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_genesis_round_trip() {
        let client = TestClient::default();
        let genesis = client.genesis().await;
        let lc = LightClient::from_genesis(
            SqlStorage::default().await.unwrap(),
            client.clone(),
            genesis.clone(),
        );
        assert_eq!(lc.genesis(), genesis);
    }

    /// Signing keys of the test client's validators, which it derives from the default seed.
    fn test_client_keys(n: usize) -> HashMap<PubKey, PrivKey> {
        (0..n as u64)
            .map(|i| PubKey::generated_from_seed_indexed(Default::default(), i))
            .collect()
    }

    /// A quorum certificate over made-up data, signed by `signers`, with the signers'
    /// positions taken from `entries`.
    fn signed_qc(
        entries: &[StakeTableEntry<PubKey>],
        keys: &HashMap<PubKey, PrivKey>,
        signers: &[PubKey],
    ) -> QuorumCertificate2<SeqTypes> {
        let total = entries
            .iter()
            .fold(U256::ZERO, |total, e| total + e.stake_amount);
        let pp = PubKey::public_parameter(entries, supermajority_threshold(total));
        let view = ViewNumber::new(1);
        let data = QuorumData2 {
            leaf_commit: Commitment::from_raw([7; 32]),
            epoch: Some(EpochNumber::new(1)),
            block_number: Some(1),
        };
        let commit = VersionedVoteData::new_infallible(
            data,
            view,
            &UpgradeLock::<SeqTypes>::new(Upgrade::trivial(DRB_AND_HEADER_UPGRADE_VERSION)),
        )
        .commit();
        let signatures: BTreeMap<_, _> = entries
            .iter()
            .enumerate()
            .filter(|(_, e)| signers.contains(&e.stake_key))
            .map(|(index, e)| {
                let signature =
                    PubKey::sign(&keys[&e.stake_key], commit.as_ref(), SchemeId::Bls).unwrap();
                (index, signature)
            })
            .collect();
        let signature = PubKey::assemble(&pp, &signatures).unwrap();
        QuorumCertificate2::create_signed_certificate(commit, data, signature, view)
    }

    /// A server that serves one epoch's registrations in another order must not change the
    /// light client's stake table: the light client either refuses the events or ends up
    /// with the network's quorum, and accepts the network's certificates, for that epoch and
    /// for the next, which it catches up from what it stored.
    ///
    /// Holds from `CANONICAL_STAKE_TABLE_ORDER_VERSION` on, the version every epoch root
    /// here has. Epochs selected before it depend on the order validators registered in,
    /// which the stake table hash does not cover: there the light client accepts and stores
    /// the reordered table, and rejects the network's certificates.
    #[tokio::test]
    #[test_log::test]
    async fn test_reordered_registrations_keep_the_quorum() {
        let db = SqlStorage::default().await.unwrap();
        let client = TestClient::default();
        client.register_network_info().await;
        client
            .set_upgrade(1, CANONICAL_STAKE_TABLE_ORDER_VERSION)
            .await;
        let genesis = client.genesis().await;
        let epoch = genesis.first_epoch_with_dynamic_stake_table;
        let keys = test_client_keys(client.quorum_for_epoch(epoch + 1).await.len());

        // A certificate of the network's committee, signed by all members but the first.
        let genuine = |network: &[StakeTableEntry<PubKey>]| {
            let signers: Vec<_> = network[1..].iter().map(|e| e.stake_key).collect();
            signed_qc(network, &keys, &signers)
        };

        client.reorder_registrations(epoch).await;
        let lc = LightClient::from_genesis(db.clone(), client.clone(), genesis.clone());
        let accepted = lc.quorum_for_epoch(epoch).await.unwrap();
        let network = client.quorum_for_epoch(epoch).await;
        assert_eq!(
            Vec::from((*accepted).clone()),
            network,
            "the reordered quorum"
        );
        accepted
            .verify_cert::<DrbAndHeaderUpgradeVersion, _>(&genuine(&network))
            .await
            .expect("the light client accepts the network's certificate");

        // The server turns honest and the light client restarts from what it stored.
        client.restore_registration_order(epoch).await;
        let lc = LightClient::from_genesis(db, client.clone(), genesis);
        for epoch in [epoch, epoch + 1] {
            let stored = lc.quorum_for_epoch(epoch).await.unwrap();
            let network = client.quorum_for_epoch(epoch).await;
            assert_eq!(Vec::from((*stored).clone()), network, "epoch {epoch}");
            stored
                .verify_cert::<DrbAndHeaderUpgradeVersion, _>(&genuine(&network))
                .await
                .expect("the light client accepts the network's certificate");
        }
    }

    /// Validators whose stakes each fit in 256 bits but together do not give no quorum.
    ///
    /// A replay accepts such events, since it bounds each validator's stake only.
    #[test]
    fn test_quorum_rejects_total_stake_overflow() {
        let half = U256::from(1) << 255;
        let mut state = StakeTableState::default();
        let delegate_half = |state: &mut StakeTableState| {
            let mut validator: RegisteredValidator<BLSPubKey> = random_validator().into();
            validator.stake = half;
            validator.delegators = [(Address::random(), half)].into_iter().collect();
            let mut events = vec![];
            register_validator_events(&mut events, &validator.try_into().unwrap());
            for event in events {
                state.apply_event(event).unwrap().unwrap();
            }
        };

        delegate_half(&mut state);
        let quorum: Vec<StakeTableEntry<PubKey>> =
            stake_table_state_to_quorum(&state, DRB_AND_HEADER_UPGRADE_VERSION)
                .unwrap()
                .into();
        assert_eq!(quorum.len(), 1);

        delegate_half(&mut state);
        let err = stake_table_state_to_quorum(&state, DRB_AND_HEADER_UPGRADE_VERSION).unwrap_err();
        assert!(err.to_string().contains("total stake"), "{err:#}");
    }

    /// Stake tables with the same hash must give the same committee, or a server could
    /// change the light client's committee without the hash check noticing.
    ///
    /// The hash does not cover the order validators registered in, so a server can serve
    /// the registrations in any order. Two things could depend on that order: who is in the
    /// committee when stakes tie at the cut-off, and where each member is listed, which is
    /// how a certificate names its signers. With the attacker's validator in place of a tied
    /// honest one, colluders short of a supermajority in the network's committee would reach
    /// one in the light client's; with the members listed in another order, the light client
    /// would reject the network's certificates. From `CANONICAL_STAKE_TABLE_ORDER_VERSION` on,
    /// neither depends on the order.
    #[tokio::test]
    #[test_log::test]
    async fn test_equal_stake_table_hashes_keep_the_committee() {
        let esp = U256::from(10).pow(U256::from(18));
        let validator = |i: u64, stake: U256| {
            let (bls, priv_key) = BLSPubKey::generated_from_seed_indexed([2; 32], i);
            let (schnorr, _) = SchnorrPubKey::generated_from_seed_indexed([2; 32], i);
            let mut x25519_key = [1u8; 32];
            x25519_key[..8].copy_from_slice(&i.to_be_bytes());
            let validator: AuthenticatedValidator<BLSPubKey> = RegisteredValidator {
                account: Address::left_padding_from(&i.to_be_bytes()),
                stake_table_key: Some(bls),
                state_ver_key: Some(schnorr),
                stake,
                commission: 1,
                delegators: [(Address::left_padding_from(&(1000 + i).to_be_bytes()), stake)]
                    .into_iter()
                    .collect(),
                authenticated: true,
                x25519_key: Some(x25519::PublicKey::try_from(x25519_key.as_slice()).unwrap()),
                p2p_addr: Some("127.0.0.1:9000".parse::<NetAddr>().unwrap()),
                slh_dsa_key: None,
            }
            .try_into()
            .unwrap();
            (priv_key, validator)
        };
        // One fewer than a committee with more stake, then two tied below them.
        let others: Vec<_> = (0..99)
            .map(|i| validator(i, U256::from(10_000 + i) * esp))
            .collect();
        let tied = U256::from(5_000) * esp;
        let honest = validator(99, tied);
        let attacker = validator(100, tied);

        let state = |order: Vec<&(PrivKey, AuthenticatedValidator<BLSPubKey>)>| {
            let mut events = vec![];
            for (_, v) in order {
                register_validator_events(&mut events, v);
            }
            let mut state = StakeTableState::default();
            for e in events {
                state.apply_event(e).unwrap().unwrap();
            }
            state
        };
        // The network saw the validators register in one order; the server serves the reverse.
        let registered: Vec<_> = others.iter().chain([&honest, &attacker]).collect();
        let network_state = state(registered.clone());
        let served_state = state(registered.into_iter().rev().collect());
        assert_eq!(network_state.commit(), served_state.commit());

        let quorum = |state: &StakeTableState, version| -> Vec<StakeTableEntry<PubKey>> {
            stake_table_state_to_quorum(state, version).unwrap().into()
        };
        let has = |q: &[StakeTableEntry<PubKey>], v: &AuthenticatedValidator<BLSPubKey>| {
            q.iter()
                .any(|e| e.stake_key == PubKey::from(v.stake_table_key.unwrap()))
        };
        // Before the canonical order the tie goes to whoever registered first, so the
        // served order swaps the attacker in. This is what makes the tie decide below.
        let reordered = quorum(&served_state, DRB_AND_HEADER_UPGRADE_VERSION);
        assert!(has(&reordered, &attacker.1) && !has(&reordered, &honest.1));

        let network = quorum(&network_state, CANONICAL_STAKE_TABLE_ORDER_VERSION);
        let served = quorum(&served_state, CANONICAL_STAKE_TABLE_ORDER_VERSION);
        assert!(has(&network, &honest.1) && !has(&network, &attacker.1));
        assert_eq!(
            served, network,
            "tables with the same hash give different committees"
        );
    }

    /// From `SLH_DSA_VERSION` on, the quorum names each member by its SLH-DSA key.
    #[test]
    fn test_quorum_at_slh_dsa_version_names_members_by_slh_dsa_key() {
        use versions::SLH_DSA_VERSION;

        let validators = [1, 2, 3].map(validator_with_slh_dsa_key);
        let state = state_of(validators.clone());

        let quorum: Vec<StakeTableEntry<PubKey>> =
            stake_table_state_to_quorum(&state, SLH_DSA_VERSION)
                .unwrap()
                .into();
        let expected: Vec<_> = validators
            .iter()
            .map(|v| StakeTableEntry {
                stake_key: slh_dsa_pub_key(v),
                stake_amount: v.stake,
            })
            .collect();
        assert_eq!(quorum, expected);
    }

    /// Below `SLH_DSA_VERSION`, the quorum names each member by its BLS key, also when the
    /// validator has an SLH-DSA key.
    #[test]
    fn test_quorum_below_slh_dsa_version_names_members_by_bls_key() {
        use versions::TIMEOUT_EPOCH_VERSION;

        let validators = [1, 2, 3].map(validator_with_slh_dsa_key);
        let state = state_of(validators.clone());
        let expected: Vec<_> = validators
            .iter()
            .map(|v| StakeTableEntry {
                stake_key: PubKey::from(v.stake_table_key.unwrap()),
                stake_amount: v.stake,
            })
            .collect();

        for version in [
            DRB_AND_HEADER_UPGRADE_VERSION,
            NEW_PROTOCOL_VERSION,
            TIMEOUT_EPOCH_VERSION,
        ] {
            let quorum: Vec<StakeTableEntry<PubKey>> =
                stake_table_state_to_quorum(&state, version).unwrap().into();
            assert_eq!(quorum, expected, "version {version}");
        }
    }

    /// A validator registered without a BLS key is left out of a quorum named by BLS keys, and
    /// is in the quorum from `SLH_DSA_VERSION` on, named by its SLH-DSA key.
    #[test]
    fn test_quorum_at_slh_dsa_version_includes_validator_without_bls_key() {
        use versions::{SLH_DSA_VERSION, TIMEOUT_EPOCH_VERSION};

        let without_bls_key = RegisteredValidator {
            stake_table_key: None,
            ..validator_with_slh_dsa_key(1)
        };
        let with_both_keys = validator_with_slh_dsa_key(2);
        let state = state_of([without_bls_key.clone(), with_both_keys.clone()]);

        let quorum: Vec<StakeTableEntry<PubKey>> =
            stake_table_state_to_quorum(&state, TIMEOUT_EPOCH_VERSION)
                .unwrap()
                .into();
        assert_eq!(
            quorum,
            vec![StakeTableEntry {
                stake_key: PubKey::from(with_both_keys.stake_table_key.unwrap()),
                stake_amount: with_both_keys.stake,
            }]
        );

        let quorum: Vec<StakeTableEntry<PubKey>> =
            stake_table_state_to_quorum(&state, SLH_DSA_VERSION)
                .unwrap()
                .into();
        assert_eq!(
            quorum,
            vec![
                StakeTableEntry {
                    stake_key: slh_dsa_pub_key(&without_bls_key),
                    stake_amount: without_bls_key.stake,
                },
                StakeTableEntry {
                    stake_key: slh_dsa_pub_key(&with_both_keys),
                    stake_amount: with_both_keys.stake,
                },
            ]
        );
    }

    /// An authenticated validator with stake, a delegator, an x25519 key, a valid p2p address,
    /// a BLS key and an SLH-DSA key: eligible at every version. Its address orders it by `seed`.
    fn validator_with_slh_dsa_key(seed: u8) -> RegisteredValidator<BLSPubKey> {
        use hotshot_contract_adapter::stake_table::SlhDsaKeyBytes;

        let stake = U256::from(1000 * u64::from(seed));
        RegisteredValidator {
            account: Address::repeat_byte(seed),
            stake_table_key: Some(BLSPubKey::generated_from_seed_indexed([seed; 32], 0).0),
            state_ver_key: Some(SchnorrPubKey::generated_from_seed_indexed([seed; 32], 0).0),
            stake,
            commission: 1,
            delegators: [(Address::repeat_byte(seed.wrapping_add(100)), stake)]
                .into_iter()
                .collect(),
            authenticated: true,
            x25519_key: Some(
                x25519::Keypair::generated_from_seed_indexed([seed; 32], 0)
                    .unwrap()
                    .public_key(),
            ),
            p2p_addr: Some(NetAddr::named(
                format!("validator-{seed}.example.com"),
                9000,
            )),
            slh_dsa_key: Some(SlhDsaKeyBytes::from([seed.wrapping_add(50); 32])),
        }
    }

    /// The SLH-DSA key of `validator` as a consensus key.
    fn slh_dsa_pub_key(validator: &RegisteredValidator<BLSPubKey>) -> PubKey {
        let bytes = validator.slh_dsa_key.expect("validator has an SLH-DSA key");
        PubKey::SlhDsa(
            hotshot_types::slh_dsa::SlhDsaPubKey::try_from(bytes.as_slice())
                .expect("32 bytes are an SLH-DSA key"),
        )
    }

    /// A stake table state with `validators` registered in the given order.
    fn state_of(
        validators: impl IntoIterator<Item = RegisteredValidator<BLSPubKey>>,
    ) -> StakeTableState {
        let validators: RegisteredValidatorMap =
            validators.into_iter().map(|v| (v.account, v)).collect();
        StakeTableState::new(
            validators,
            HashSet::new(),
            HashSet::new(),
            HashSet::new(),
            HashSet::new(),
            HashSet::new(),
        )
    }
}

#[cfg(all(test, feature = "rlp"))]
mod rlp_test {
    use alloy::primitives::U256;
    use alloy_rlp::{Decodable, Encodable};
    use hotshot_types::traits::signature_key::SignatureKey;

    use super::*;

    #[test_log::test]
    fn rlp_genesis_round_trip() {
        let genesis = Genesis {
            epoch_height: 1000,
            first_epoch_with_dynamic_stake_table: EpochNumber::new(3),
            stake_table: vec![StakeTableEntry {
                stake_key: PubKey::generated_from_seed_indexed(
                    Default::default(),
                    Default::default(),
                )
                .0,
                stake_amount: U256::MAX,
            }],
            chain_id: DECAF_CHAIN_ID,
        };

        let mut buf = vec![];
        genesis.encode(&mut buf);

        let mut buf = buf.as_slice();
        assert_eq!(genesis, Genesis::decode(&mut buf).unwrap());
        assert!(buf.is_empty());
    }
}
