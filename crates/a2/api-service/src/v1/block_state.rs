//! The v1 block-state routes: paths in the block tree that a header commits to.
//!
//! The store keeps no tree, only the frontier after each height: the path to the tree's newest
//! leaf. A path is assembled from those frontiers, as [`V1::block_path`] describes, and checked
//! against the root the header names.

use std::{cmp::Ordering, collections::HashMap, sync::Arc};

use anyhow::{Context, ensure};
use committable::Commitment;
use espresso_api::{
    error::AvailabilityError,
    v1::{BlockStateApi, Snapshot, merklized_state::BlockStatePath},
};
use espresso_types::{BLOCK_MERKLE_TREE_HEIGHT, BlockMerkleCommitment, BlockMerkleTree, Header};
use hotshot_types::data::BlockNumber;
use jf_merkle_tree_compat::{
    DigestAlgorithm, MerkleCommitment, MerkleTreeScheme,
    internal::MerkleNode,
    prelude::{Sha3Digest, Sha3Node},
};
use tagged_base64::TaggedBase64;

use super::{V1, error};
use crate::reader::Wait;

/// How many children a node of the block tree has.
const ARITY: u64 = BlockMerkleTree::ARITY as u64;

/// A node of the block tree, as a path holds it.
type BlockMerkleNode = MerkleNode<Commitment<Header>, u64, Sha3Node>;

#[tonic::async_trait]
impl BlockStateApi for V1 {
    /// The path to `key` in the tree the header of the snapshot's height commits to, which holds
    /// the blocks before it. A key the tree lacks gets the path that proves it absent, as in
    /// `espresso-node`.
    async fn get_block_state_path(
        &self,
        snapshot: Snapshot,
        key: String,
    ) -> anyhow::Result<BlockStatePath> {
        let bad_request = |message: &str| AvailabilityError::BadRequest(message.into());
        let key: u64 = key
            .parse()
            .map_err(|_| bad_request("failed to parse Key param"))?;
        ensure!(
            key < ARITY.pow(BLOCK_MERKLE_TREE_HEIGHT as u32),
            bad_request("key beyond the block tree")
        );
        let (height, root) = match snapshot {
            Snapshot::Height(height) => (height, None),
            Snapshot::Commit(commit) => {
                let parsed: TaggedBase64 = commit
                    .parse()
                    .map_err(|_| bad_request("failed to parse commit param"))?;
                let root: BlockMerkleCommitment = (&parsed)
                    .try_into()
                    .map_err(|_| bad_request("failed to parse commit param"))?;
                (root.size(), Some(root))
            },
        };
        let item = self.0.reader.item(height, Wait::Briefly).await;
        let header_root = item
            .map_err(error)?
            .proposal
            .block_header()
            .block_merkle_tree_root();
        if let Some(root) = root.filter(|&root| root != header_root) {
            let message = format!("no stored header commits to {root}");
            return Err(AvailabilityError::NotFound(message).into());
        }
        let path = self.block_path(height, key).await?;
        let root = header_root.digest();
        let proven = match key < height {
            true => path.verify_membership_proof::<Sha3Digest>(&root)?.is_ok(),
            false => path.verify_non_membership_proof::<Sha3Digest>(&root)?,
        };
        ensure!(
            proven,
            "the path to {key} does not match the root of height {height}"
        );
        Ok(path)
    }

    /// The newest height whose tree the store keeps the frontier of.
    async fn get_block_state_height(&self) -> anyhow::Result<u64> {
        let newest = self.0.reader.store().newest_state_row().await?;
        Ok(newest.map_or(0, |(height, _)| height.u64()))
    }
}

impl V1 {
    /// The path to `key` in the block tree of the first `leaves` blocks, which the header of
    /// height `leaves` commits to; the path that proves `key` absent if it is `leaves` or later.
    ///
    /// The store keeps after each height the frontier of the block tree: the path to its newest
    /// leaf. The children of a node on the path are read from the frontier of the newest leaf
    /// under it: its children up to that leaf are complete then, and those after it empty. So a
    /// path takes a frontier per level at most, and fewer the closer `key` is to `leaves`. A node
    /// with no leaf under it is empty.
    pub(super) async fn block_path(&self, leaves: u64, key: u64) -> anyhow::Result<BlockStatePath> {
        let mut frontiers = HashMap::new();
        let leaf = match key < leaves {
            true => self.frontier(&mut frontiers, key).await?.0.proof[0].clone(),
            false => BlockMerkleNode::Empty,
        };
        let mut proof = vec![leaf];
        for level in 1..=BLOCK_MERKLE_TREE_HEIGHT {
            let below = ARITY.pow(level as u32 - 1);
            let parent = key / below / ARITY;
            let first = parent * ARITY * below;
            if first >= leaves {
                proof.push(BlockMerkleNode::Empty);
                continue;
            }
            let newest = (first + ARITY * below - 1).min(leaves - 1);
            let (frontier, values) = self.frontier(&mut frontiers, newest).await?;
            let edge = newest / below;
            let values = child_values(&frontier.proof[level], parent, edge, values[level - 1])?;
            let value = digest(&values)?;
            let children = values
                .into_iter()
                .enumerate()
                .map(|(n, value)| {
                    Arc::new(match (parent * ARITY + n as u64).cmp(&edge) {
                        Ordering::Greater => BlockMerkleNode::Empty,
                        _ => BlockMerkleNode::ForgettenSubtree { value },
                    })
                })
                .collect();
            proof.push(BlockMerkleNode::Branch { value, children });
        }
        Ok(BlockStatePath { pos: key, proof })
    }

    /// The frontier whose newest leaf is `leaf`, the one the store keeps after height `leaf + 1`,
    /// with the value of each node of its path from the leaf up.
    async fn frontier(
        &self,
        read: &mut HashMap<u64, (BlockStatePath, Vec<Sha3Node>)>,
        leaf: u64,
    ) -> anyhow::Result<(BlockStatePath, Vec<Sha3Node>)> {
        if let Some(found) = read.get(&leaf) {
            return Ok(found.clone());
        }
        let row = self.0.reader.store().state_row(BlockNumber::new(leaf + 1));
        let row = row.await?.ok_or_else(|| {
            AvailabilityError::NotFound(format!("no state kept after height {}", leaf + 1))
        })?;
        let frontier = row.frontier.context("an empty block tree after a block")?;
        ensure!(
            frontier.proof.len() == BLOCK_MERKLE_TREE_HEIGHT + 1,
            "a frontier of another tree height"
        );
        ensure!(
            frontier.pos == leaf,
            "the frontier after {} is of leaf {}",
            leaf + 1,
            frontier.pos
        );
        let mut values = vec![frontier.proof[0].value()];
        for (level, node) in frontier.proof.iter().enumerate().skip(1) {
            let edge = leaf / ARITY.pow(level as u32 - 1);
            let data = child_values(node, edge / ARITY, edge, values[level - 1])?;
            values.push(digest(&data)?);
        }
        read.insert(leaf, (frontier.clone(), values.clone()));
        Ok((frontier, values))
    }
}

/// The values of the children of `node`, whose children are `parent * ARITY + n` at their level,
/// in the tree whose newest node at that level is `edge`, of value `edge_value`.
fn child_values(
    node: &BlockMerkleNode,
    parent: u64,
    edge: u64,
    edge_value: Sha3Node,
) -> anyhow::Result<Vec<Sha3Node>> {
    let BlockMerkleNode::Branch { children, .. } = node else {
        anyhow::bail!("expected a branch node in the frontier");
    };
    ensure!(
        children.len() == ARITY as usize,
        "a frontier branch of {} children",
        children.len()
    );
    Ok(children
        .iter()
        .enumerate()
        .map(|(n, child)| match (parent * ARITY + n as u64).cmp(&edge) {
            Ordering::Less => child.value(),
            Ordering::Equal => edge_value,
            Ordering::Greater => Sha3Node::default(),
        })
        .collect())
}

/// The value of a branch whose children have `values`.
fn digest(values: &[Sha3Node]) -> anyhow::Result<Sha3Node> {
    Ok(<Sha3Digest as DigestAlgorithm<
        Commitment<Header>,
        u64,
        _,
    >>::digest(values)?)
}
