//! The v1 reward-state and reward-state-v2 routes, as main's nodes answer them.
//!
//! Main's nodes keep proofs of the reward balances at the epoch boundaries the light client
//! contract has finalized, and the whole v2 reward tree at every epoch boundary. A height resolves
//! to the newest epoch boundary at or before it. Here the tree of a boundary is rebuilt from the
//! reward balances the store keeps after it, and the proofs are cut from it. So the routes of
//! proofs need an L1 provider, to tell which boundaries are finalized, and answer 501 without
//! one. Main's nodes keep no nodes of the v1 tree, nor paths of either tree, any more; these
//! routes answer as main's nodes do. Heights before V0.5, where rewards accrued per block, have no
//! proofs kept.

use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};

use alloy::primitives::Address;
use anyhow::{Context, anyhow, ensure};
use either::Either;
use espresso_api::{
    error::AvailabilityError,
    v1::{
        RewardApi, Snapshot,
        reward_state_v2::{RewardStatePathV1, RewardStatePathV2},
    },
};
use espresso_types::{
    v0::sparse_mt::KeccakNode,
    v0_3::{
        REWARD_MERKLE_TREE_V1_HEIGHT, RewardAccountProofV1, RewardAccountQueryDataV1,
        RewardAccountV1, RewardAmount, RewardMerkleTreeV1,
    },
    v0_4::{
        REWARD_MERKLE_TREE_V2_HEIGHT, RewardAccountQueryDataV2, RewardAccountV2,
        RewardMerkleCommitmentV2, RewardMerkleProofV2, RewardMerkleTreeV2,
    },
    v0_6::{RewardAccountProofV2, RewardClaimError},
};
use hotshot_contract_adapter::reward::RewardClaimInput;
use hotshot_types::{
    data::BlockNumber,
    utils::{epoch_from_block_number, is_last_block},
};
use jf_merkle_tree_compat::{
    Element, Index, MerkleCommitment, MerkleTreeScheme, NodeValue,
    prelude::{MerkleNode, MerkleProof, Sha3Node},
};
use moka::{future::Cache, policy::EvictionPolicy};
use tagged_base64::TaggedBase64;
use tokio::sync::Semaphore;
use versions::EPOCH_REWARD_VERSION;

use super::{V1, error, not_served};
use crate::reader::Wait;

/// How many rebuilt reward trees an API service keeps: those of the two boundaries asked last.
///
/// Most requests ask the boundary the light client contract has finalized and the newest.
const TREES_KEPT: u64 = 2;

/// How many reward trees an API service rebuilds at once.
///
/// Requests for other boundaries wait, so that requests for many boundaries do not build many
/// trees at once.
const TREE_BUILDS: usize = 1;

/// How many more boundaries may wait for a rebuild.
///
/// A request for yet another boundary is answered 503 at once, so that clients cannot queue more
/// work than this. Requests for a boundary that is being rebuilt or waits join that rebuild.
const TREES_WAITING: usize = 3;

/// The most balances one `reward-amounts` answer holds, as in main's API.
const AMOUNTS_LIMIT: u64 = 10_000;

#[tonic::async_trait]
impl RewardApi for V1 {
    /// The newest height whose state the store keeps, as for both trees in main's API.
    async fn get_reward_state_height(&self) -> anyhow::Result<u64> {
        let newest = self.0.reader.store().newest_state_row().await?;
        Ok(newest.map_or(0, |(height, _)| height.u64()))
    }

    async fn get_reward_state_v2_height(&self) -> anyhow::Result<u64> {
        self.get_reward_state_height().await
    }

    /// The balance and proof of `address` in the v1 reward tree after `height`, if the tree is
    /// empty: zero, and the proof that the tree lacks it.
    ///
    /// The tree is empty from V0.4 on. Main's nodes keep no nodes of a V0.3 tree that is not
    /// empty.
    async fn get_reward_account_proof_v1(
        &self,
        height: u64,
        address: String,
    ) -> anyhow::Result<RewardAccountQueryDataV1> {
        let account: RewardAccountV1 = address
            .parse()
            .map_err(|_| bad_request(format!("invalid ethereum address: {address}")))?;
        let proof = async {
            let newest = self.0.reader.newest().await.map_err(error)?;
            let blocks = newest.map_or(0, |newest| newest + 1);
            ensure!(blocks > 0, "no blocks available");
            ensure!(
                height < blocks,
                "requested height {height} is not yet available (latest block height: {blocks})"
            );
            let item = self.0.reader.item(height, Wait::Briefly).await;
            let header = item.map_err(error)?.proposal.block_header().clone();
            if let Either::Left(root) = header.reward_merkle_tree_root() {
                ensure!(
                    root.digest() == Sha3Node::default(),
                    "missing data in merklized state"
                );
            }
            let empty = RewardMerkleTreeV1::new(REWARD_MERKLE_TREE_V1_HEIGHT);
            let (proof, balance) = RewardAccountProofV1::prove(&empty, account.into())
                .context("the empty tree forgot the account")?;
            Ok(RewardAccountQueryDataV1 { balance, proof })
        };
        proof.await.map_err(|err| {
            not_found(format!(
                "failed to load v1 reward account {address} at height {height}: {err:#}"
            ))
        })
    }

    async fn get_reward_claim_input(
        &self,
        block_height: u64,
        address: String,
    ) -> anyhow::Result<RewardClaimInput> {
        let proof = self.reward_proof(block_height, &address).await?;
        proof.to_reward_claim_input().map_err(|err| match err {
            RewardClaimError::ZeroRewardError => not_found(format!(
                "zero reward balance for {address} at height {block_height}"
            )),
            RewardClaimError::ProofConversionError(err) => anyhow!(
                "failed to create solidity proof for {address} at height {block_height}: {err}"
            ),
        })
    }

    async fn get_reward_balance(
        &self,
        height: u64,
        address: String,
    ) -> anyhow::Result<RewardAmount> {
        Ok(RewardAmount(
            self.reward_proof(height, &address).await?.balance,
        ))
    }

    async fn get_latest_reward_balance(&self, address: String) -> anyhow::Result<RewardAmount> {
        Ok(RewardAmount(
            self.latest_reward_proof(&address).await?.balance,
        ))
    }

    async fn get_reward_account_proof(
        &self,
        height: u64,
        address: String,
    ) -> anyhow::Result<RewardAccountQueryDataV2> {
        self.reward_proof(height, &address).await
    }

    async fn get_latest_reward_account_proof(
        &self,
        address: String,
    ) -> anyhow::Result<RewardAccountQueryDataV2> {
        self.latest_reward_proof(&address).await
    }

    /// The balances of the tree after `height` from `offset` on, at most `limit` of them, in the
    /// tree's order, each answer reversed, as main's API gives them.
    async fn get_reward_amounts(
        &self,
        height: u64,
        offset: u64,
        limit: u64,
    ) -> anyhow::Result<Vec<(Address, RewardAmount)>> {
        if limit > AMOUNTS_LIMIT {
            return Err(bad_request(format!(
                "limit {limit} exceeds maximum allowed value of {AMOUNTS_LIMIT}"
            )));
        }
        let balances = self.kept_tree_balances(height).await?;
        let offset = usize::try_from(offset).unwrap_or(usize::MAX);
        if offset > balances.len() {
            return Err(not_found(format!("offset {offset} out of bounds")));
        }
        let end = offset.saturating_add(limit as usize).min(balances.len());
        Ok(balances[offset..end]
            .iter()
            .rev()
            .map(|(account, amount)| (account.0, *amount))
            .collect())
    }

    /// The tree after `height` as main's nodes keep it: the bincode of its balances in the
    /// tree's order.
    async fn get_reward_merkle_tree_v2(&self, height: u64) -> anyhow::Result<Vec<u8>> {
        let balances = self.kept_tree_balances(height).await?;
        Ok(bincode::serialize(&balances)?)
    }

    /// No path of the v1 tree, which main's nodes keep no paths of; see [`empty_path`].
    async fn get_reward_state_path_v1(
        &self,
        snapshot: Snapshot,
        key: String,
    ) -> anyhow::Result<RewardStatePathV1> {
        let snapshot = path_snapshot(&snapshot)?;
        let key: RewardAccountV1 = key
            .parse()
            .map_err(|_| bad_request("failed to parse Key param"))?;
        empty_path(
            self.empty_snapshot(snapshot).await?,
            key,
            REWARD_MERKLE_TREE_V1_HEIGHT,
        )
    }

    /// No path of the v2 tree, which main's nodes keep no paths of; see [`empty_path`].
    async fn get_reward_state_path_v2(
        &self,
        snapshot: Snapshot,
        key: String,
    ) -> anyhow::Result<RewardStatePathV2> {
        let snapshot = path_snapshot(&snapshot)?;
        let key: RewardAccountV2 = key
            .parse()
            .map_err(|_| bad_request("failed to parse Key param"))?;
        empty_path(
            self.empty_snapshot(snapshot).await?,
            key,
            REWARD_MERKLE_TREE_V2_HEIGHT,
        )
    }
}

/// The v2 reward trees of the latest boundaries asked, rebuilt from the balances the store keeps.
pub(crate) struct RewardTrees {
    trees: Cache<u64, Arc<RewardMerkleTreeV2>>,

    /// A permit for each tree that may be rebuilt at once.
    pub(super) builds: Arc<Semaphore>,

    /// A permit for each boundary that may be rebuilt or wait for a rebuild.
    pub(super) queue: Arc<Semaphore>,

    /// The boundaries whose kept balances do not lead to their header's root.
    ///
    /// They are not rebuilt again until the process restarts, as the balances and headers kept
    /// do not change.
    pub(super) unprovable: Mutex<HashSet<u64>>,
}

impl RewardTrees {
    pub(crate) fn new() -> Self {
        Self {
            trees: Cache::builder()
                .max_capacity(TREES_KEPT)
                .eviction_policy(EvictionPolicy::lru())
                .build(),
            builds: Arc::new(Semaphore::new(TREE_BUILDS)),
            queue: Arc::new(Semaphore::new(TREE_BUILDS + TREES_WAITING)),
            unprovable: Default::default(),
        }
    }
}

impl V1 {
    /// The balance and proof of `address` after `height`, as main's nodes keep them at the
    /// boundary `height` resolves to, once the light client contract has finalized it.
    async fn reward_proof(
        &self,
        height: u64,
        address: &str,
    ) -> anyhow::Result<RewardAccountQueryDataV2> {
        let account = parse_address(address)?;
        let finalized = self.finalized_boundary().await?;
        let proof = async {
            let newest = self.0.reader.newest().await.map_err(error)?;
            ensure!(
                newest.is_some_and(|newest| height <= newest),
                "leaf {height} not available"
            );
            self.ensure_epoch_rewards(height).await?;
            let boundary = proof_boundary(height, self.0.epoch_height)
                .context("no reward proofs before the first epoch boundary")?;
            self.ensure_epoch_rewards(boundary).await?;
            ensure!(
                finalized.is_some_and(|finalized| boundary <= finalized),
                "Missing proofs at height {boundary} (resolved from {height})"
            );
            self.prove(boundary, account).await
        };
        proof.await.map_err(|err| {
            failed(
                err,
                format!("failed to load reward account {address} at height {height}"),
            )
        })
    }

    /// The balance and proof of `address` at the boundary the light client contract has
    /// finalized, which main's nodes keep the newest proofs of.
    ///
    /// While the store's state is behind that boundary, it is the newest boundary the store
    /// keeps the state after, as main's nodes answer their newest proof kept.
    async fn latest_reward_proof(&self, address: &str) -> anyhow::Result<RewardAccountQueryDataV2> {
        let account = parse_address(address)?;
        let finalized = self.finalized_boundary().await?;
        let proof = async {
            let finalized = finalized.context("no epoch boundary finalized yet")?;
            let newest = self.0.reader.store().newest_state_row().await?;
            let (newest, _) = newest.context("no state kept yet")?;
            let kept = proof_boundary(newest.u64(), self.0.epoch_height)
                .context("no state kept after an epoch boundary yet")?;
            let boundary = finalized.min(kept);
            self.ensure_epoch_rewards(boundary).await?;
            self.prove(boundary, account).await
        };
        proof.await.map_err(|err| {
            failed(
                err,
                format!("failed to load latest reward account {address}"),
            )
        })
    }

    /// The newest epoch boundary the light client contract has finalized, if any, read through
    /// the L1 provider.
    ///
    /// It fails with 501 without an L1 provider, and with 500 if L1 cannot be read, unlike the
    /// proofs' other failures: main's nodes do not read L1 to answer. Without a stake table
    /// contract no boundary is finalized.
    async fn finalized_boundary(&self) -> anyhow::Result<Option<u64>> {
        let l1 = self.0.l1.as_ref();
        let l1 = l1.ok_or_else(|| not_served("reward proofs without an L1 provider"))?;
        let newest = self.newest_header().await;
        let newest = newest.map_err(|err| not_found(format!("{err:#}")))?;
        let Some(stake_table) = newest.and_then(|(_, config)| config.stake_table_contract) else {
            return Ok(None);
        };
        let finalized = l1.finalized_height(stake_table).await?;
        Ok(proof_boundary(finalized, self.0.epoch_height))
    }

    /// Refuses `height` if its header is from before V0.5.
    ///
    /// Rewards accrued per block then, and main's nodes kept proofs of such heights themselves,
    /// and only for a while.
    async fn ensure_epoch_rewards(&self, height: u64) -> anyhow::Result<()> {
        let item = self
            .0
            .reader
            .item(height, Wait::Briefly)
            .await
            .map_err(error)?;
        let version = item.proposal.block_header().version();
        ensure!(
            version >= EPOCH_REWARD_VERSION,
            "no epoch reward proofs available at height {height} of version {version}"
        );
        Ok(())
    }

    /// The balance and proof of `account` in the tree after `boundary`; an account without a
    /// balance has no proof, as main's nodes keep proofs of balances only.
    async fn prove(
        &self,
        boundary: u64,
        account: Address,
    ) -> anyhow::Result<RewardAccountQueryDataV2> {
        let tree = self.reward_tree(boundary).await?;
        let (proof, balance) =
            RewardAccountProofV2::prove(&tree, account).context("the reward tree forgot it")?;
        ensure!(
            matches!(proof.proof, RewardMerkleProofV2::Presence(_)),
            "Missing proofs at height {boundary} for account {account}"
        );
        Ok(RewardAccountQueryDataV2 { balance, proof })
    }

    /// The balances of the tree after `height` in the tree's order, if main's nodes keep that
    /// tree: at genesis and at every epoch boundary.
    async fn kept_tree_balances(
        &self,
        height: u64,
    ) -> anyhow::Result<Vec<(RewardAccountV2, RewardAmount)>> {
        let balances = async {
            ensure!(
                height == 0 || is_last_block(height, self.0.epoch_height),
                "height {height} is not an epoch boundary"
            );
            let tree = self.reward_tree(height).await?;
            Ok(tree
                .iter()
                .map(|(account, amount)| (*account, *amount))
                .collect())
        };
        balances.await.map_err(|err| {
            failed(
                err,
                format!("failed to load reward tree at height {height}"),
            )
        })
    }

    /// The v2 reward tree after `height`, rebuilt from the balances the store keeps, if they lead
    /// to the root of the height's header.
    ///
    /// A pruned height is refused even while its tree is cached, so that every API service
    /// answers it alike. If too many other boundaries wait for a rebuild, it fails with 503. A
    /// rebuild that no request waits for any more stops before it starts, but one that has
    /// started finishes, and keeps its permits until then.
    ///
    /// The balances are read only once the store keeps the state after `height`: before, they are
    /// those after the newest height it keeps the state after.
    async fn reward_tree(&self, height: u64) -> anyhow::Result<Arc<RewardMerkleTreeV2>> {
        let bounds = self.0.reader.bounds().await.map_err(error)?;
        ensure!(height >= bounds.floor.u64(), "height {height} is pruned");
        let trees = &self.0.reward_trees;
        let unprovable = || -> anyhow::Error {
            anyhow!("the reward balances kept after height {height} do not lead to its root")
        };
        if trees.unprovable.lock().unwrap().contains(&height) {
            return Err(unprovable());
        }
        let build = async {
            let row = self.0.reader.store().state_row(BlockNumber::new(height));
            row.await?
                .with_context(|| format!("no state kept after height {height}"))?;
            let queued = trees.queue.clone().try_acquire_owned().map_err(|_| {
                AvailabilityError::Unavailable("too many reward trees are being rebuilt".into())
            })?;
            let permit = trees.builds.clone().acquire_owned().await?;
            let item = self
                .0
                .reader
                .item(height, Wait::Briefly)
                .await
                .map_err(error)?;
            let Either::Right(root) = item.proposal.block_header().reward_merkle_tree_root() else {
                anyhow::bail!("height {height} has no v2 reward tree");
            };
            let stored = self
                .0
                .reader
                .store()
                .reward_balances(BlockNumber::new(height));
            let stored = stored
                .await?
                .with_context(|| format!("no reward balances kept after height {height}"))?;
            let tree = tokio::task::spawn_blocking(move || {
                let _permits = (queued, permit);
                RewardMerkleTreeV2::from_kv_set(REWARD_MERKLE_TREE_V2_HEIGHT, stored.balances)
            });
            let tree = tree.await??;
            if tree.commitment() != root {
                trees.unprovable.lock().unwrap().insert(height);
                return Err(unprovable());
            }
            Ok(Arc::new(tree))
        };
        let tree = trees.trees.try_get_with(height, build).await;
        tree.map_err(|err: Arc<anyhow::Error>| match err.downcast_ref() {
            Some(AvailabilityError::Unavailable(message)) => {
                AvailabilityError::Unavailable(message.clone()).into()
            },
            _ => anyhow!("{err:#}"),
        })
    }

    /// Whether the tree of a path's `snapshot` is empty: for a height, whether the reward root of
    /// its header is the default digest, the root of an empty tree, if the store keeps the state
    /// after the height, as main's nodes look up a path's snapshot.
    ///
    /// A commitment is taken as main's nodes take it when they find a header with it as its root.
    async fn empty_snapshot(&self, snapshot: Either<u64, bool>) -> anyhow::Result<bool> {
        let height = match snapshot {
            Either::Left(height) => height,
            Either::Right(empty) => return Ok(empty),
        };
        let item = self.0.reader.item(height, Wait::Briefly).await;
        let item = item.map_err(error)?;
        let row = self.0.reader.store().state_row(BlockNumber::new(height));
        row.await?
            .ok_or_else(|| not_found(format!("no state kept after height {height}")))?;
        Ok(
            match item.proposal.block_header().reward_merkle_tree_root() {
                Either::Left(root) => root.digest() == Sha3Node::default(),
                Either::Right(root) => root.digest() == KeccakNode::default(),
            },
        )
    }
}

/// The height of a path's snapshot, or for a commitment whether it is the root of an empty tree.
///
/// Both trees' commitments are 32-byte digests under the same tag, so either parses as the
/// other, as in main's nodes.
fn path_snapshot(snapshot: &Snapshot) -> anyhow::Result<Either<u64, bool>> {
    match snapshot {
        Snapshot::Height(height) => Ok(Either::Left(*height)),
        Snapshot::Commit(commit) => {
            let parsed: TaggedBase64 = commit
                .parse()
                .map_err(|_| bad_request("failed to parse commit param"))?;
            let root: RewardMerkleCommitmentV2 = (&parsed)
                .try_into()
                .map_err(|_| bad_request("failed to parse commit param"))?;
            Ok(Either::Right(root.digest() == KeccakNode::default()))
        },
    }
}

/// The path of `key` in a tree of `height`, as main's nodes answer it: they keep no node of the
/// reward trees, so they prove only that an `empty` tree lacks the key, with a path of empty
/// nodes, and find no path in any other tree.
fn empty_path<E: Element, K: Index, T: NodeValue, const N: usize>(
    empty: bool,
    key: K,
    height: usize,
) -> anyhow::Result<MerkleProof<E, K, T, N>> {
    if !empty {
        return Err(not_found("missing data in merklized state"));
    }
    Ok(MerkleProof {
        pos: key,
        proof: vec![MerkleNode::Empty; height + 1],
    })
}

/// The newest epoch boundary at or before `height` whose rewards main's nodes keep proofs of:
/// `height` itself if it ends an epoch, else the end of the epoch before. None before the end of
/// the first epoch.
fn proof_boundary(height: u64, epoch_height: u64) -> Option<u64> {
    let boundary = if is_last_block(height, epoch_height) {
        height
    } else {
        epoch_from_block_number(height, epoch_height).saturating_sub(1) * epoch_height
    };
    (boundary > 0).then_some(boundary)
}

fn parse_address(address: &str) -> anyhow::Result<Address> {
    address
        .parse()
        .map_err(|_| bad_request(format!("invalid ethereum address: {address}")))
}

/// `err` as main's nodes answer it, 404 with `context`, unless too many reward trees are being
/// rebuilt: main's nodes never rebuild one, so the 503 is a2's own.
fn failed(err: anyhow::Error, context: String) -> anyhow::Error {
    match err.downcast_ref() {
        Some(AvailabilityError::Unavailable(_)) => err,
        _ => not_found(format!("{context}: {err:#}")),
    }
}

fn not_found(message: impl Into<String>) -> anyhow::Error {
    AvailabilityError::NotFound(message.into()).into()
}

fn bad_request(message: impl Into<String>) -> anyhow::Error {
    AvailabilityError::BadRequest(message.into()).into()
}
